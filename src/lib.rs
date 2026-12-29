//! Ruby parser plugin — full-parse mode.
//!
//! Handles `.rb`, `.rake`, `.gemspec` files.  The host parses source with
//! tree-sitter-ruby and sends the CST as JSON.

use intentumdiff_plugin_sdk::{
    cst::CstNode,
    hash::structural_hash_with_memo,
    tree::{SemanticNode, SemanticNodeBuilder},
};

wit_bindgen::generate!({
    path: "wit/plugin.wit",
    world: "parser-plugin",
});

use crate::exports::intentdiff::plugin::parser::ExamplePair;
use crate::exports::intentdiff::plugin::parser::Guest;
use crate::exports::intentdiff::plugin::parser::LanguageInfoRecord;
use crate::exports::intentdiff::plugin::parser::ParserMode;

const PLUGIN_METADATA: &str = include_str!("../plugin_metadata.info");

fn language_info_for(ids: Vec<String>) -> Vec<LanguageInfoRecord> {
    let metadata = intentumdiff_plugin_sdk::metadata::parse_plugin_metadata(PLUGIN_METADATA);
    ids.into_iter()
        .map(|language_id| {
            let info = metadata.language_or_default(&language_id);
            LanguageInfoRecord {
                language_id: info.language_id,
                language_name: info.language_name,
                language_short_name: info.language_short_name,
                monaco_language: info.monaco_language,
                default_filename: info.default_filename,
                language_file_extensions: info.language_file_extensions,
                author: metadata.author().to_string(),
                plugin_version: metadata.plugin_version().to_string(),
                last_updated: metadata.last_updated().to_string(),
            }
        })
        .collect()
}
struct RubyParser;

const TRIVIA: &[&str] = &["comment", "whitespace"];

const SEMANTIC_TYPES: &[&str] = &[
    // Root
    "program",
    // Definitions
    "class",
    "module",
    "method",
    "singleton_method",
    "singleton_class",
    // Body / control flow
    "assignment",
    "operator_assignment",
    "return",
    "yield",
    "if",
    "unless",
    "case",
    "when",
    "while",
    "until",
    "for",
    "begin",
    "rescue",
    "ensure",
    "raise",
    "retry",
    "break",
    "next",
    "redo",
    // Calls / requires
    "call",
    "method_call",
    "identifier",
    "constant",
    // Literals
    "string",
    "integer",
    "float",
    "true",
    "false",
    "nil",
    "symbol",
    "array",
    "hash",
    "block",
    "do_block",
    "lambda",
    // Requires
    "require",
    "require_relative",
];

fn is_semantic(node_type: &str) -> bool {
    SEMANTIC_TYPES.contains(&node_type)
}

fn label_for(node: &CstNode) -> String {
    if node.is_leaf() {
        return node.text_or_empty().to_string();
    }
    // Literal containers label with their captured source text (SDK-shared, issue #47).
    if let Some(label) = intentumdiff_plugin_sdk::ts_convert::literal_label(node) {
        return label;
    }
    match node.node_type.as_str() {
        "class" | "module" | "singleton_class" => {
            for child in &node.children {
                if child.node_type == "constant"
                    || child.node_type == "scope_resolution"
                    || child.node_type == "identifier"
                {
                    return child.text_or_empty().to_string();
                }
            }
        }
        "method" | "singleton_method" => {
            for child in &node.children {
                if child.node_type == "identifier" || child.node_type == "constant" {
                    return child.text_or_empty().to_string();
                }
            }
        }
        _ => {}
    }
    for child in &node.children {
        if child.node_type == "identifier" || child.node_type == "constant" {
            return child.text_or_empty().to_string();
        }
    }
    node.node_type.clone()
}

fn is_class_like(node_type: &str) -> bool {
    matches!(node_type, "class" | "module" | "singleton_class")
}

fn is_method_like(node_type: &str) -> bool {
    matches!(
        node_type,
        "method" | "singleton_method" | "lambda" | "block" | "do_block"
    )
}

fn convert(
    node: &CstNode,
    id_prefix: &str,
    parent_class: Option<&str>,
    memo: &mut std::collections::HashMap<usize, String>,
) -> Option<SemanticNode> {
    convert_semantic_classed(
        node,
        id_prefix,
        parent_class,
        memo,
        &|_| false,
        &is_semantic,
        &is_class_like,
        &is_method_like,
        &label_for,
    )
}



use intentumdiff_plugin_sdk::ts_convert::{convert_semantic_classed, node_to_cst};

/// Deepest tree-sitter tree the recursive CST conversion will walk. Some inputs nest one
/// level per character or line (`[[[[`, `((((`), and a few thousand levels overflow the
/// stack, which in the Wasm sandbox is a trap rather than an error. In the sandbox the stack
/// holds about 800 levels, so this leaves half of it free.
const MAX_TREE_DEPTH: usize = 400;

/// Deepest JSON nesting of the output: two levels for each node of the deepest tree. The engine
/// reads far deeper ones and cuts them itself (core #428). Before that it read 128 levels, and a
/// file nested deeper was refused either way.
const MAX_OUTPUT_JSON_DEPTH: usize = 2 * MAX_TREE_DEPTH + 2;

/// The same limit for a file with syntax errors, where deep nesting is mostly the grammar's
/// recovery and not something the author wrote. It is the depth every JSON reader takes, and
/// the depth the SDK's hostile-input check reads.
const MAX_BROKEN_JSON_DEPTH: usize = 128;

fn error_envelope(message: &str) -> String {
    serde_json::json!({ "error": message }).to_string()
}

/// Depth of the tree-sitter tree, measured without recursion.
fn tree_depth(root: tree_sitter::Node<'_>) -> usize {
    let mut cursor = root.walk();
    let (mut depth, mut max) = (1usize, 1usize);
    loop {
        if cursor.goto_first_child() {
            depth += 1;
            max = max.max(depth);
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return max;
            }
            depth -= 1;
        }
    }
}

/// Nesting depth of serialised JSON (strings skipped).
fn json_depth(text: &str) -> usize {
    let (mut depth, mut max, mut in_string, mut escaped) = (0usize, 0usize, false, false);
    for byte in text.bytes() {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
        } else {
            match byte {
                b'"' => in_string = true,
                b'[' | b'{' => {
                    depth += 1;
                    max = max.max(depth);
                }
                b']' | b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    max
}

fn bounded_output(json: String, has_errors: bool) -> String {
    let limit = if has_errors { MAX_BROKEN_JSON_DEPTH } else { MAX_OUTPUT_JSON_DEPTH };
    let depth = json_depth(&json);
    if depth > limit {
        return error_envelope(&format!(
            "Ruby semantic tree nests {depth} JSON levels deep (limit {limit})"
        ));
    }
    json
}

/// The syntax tree, and whether the grammar found errors in the file.
fn parse_source(source: &str) -> Result<(CstNode, bool), String> {
    let mut parser = tree_sitter::Parser::new();
    let lang = tree_sitter_ruby::LANGUAGE.into();
    parser
        .set_language(&lang)
        .map_err(|_| "Failed to load ruby grammar".to_string())?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| "Parse failed".to_string())?;
    let depth = tree_depth(tree.root_node());
    if depth > MAX_TREE_DEPTH {
        return Err(format!("Ruby syntax tree nests {depth} levels deep (limit {MAX_TREE_DEPTH})"));
    }
    Ok((node_to_cst(tree.root_node(), source.as_bytes()), tree.root_node().has_error()))
}

fn process_impl(source: &str) -> String {
    let (root, has_errors) = match parse_source(source) {
        Ok(n) => n,
        Err(e) => return error_envelope(&e),
    };
    let mut memo: std::collections::HashMap<usize, String> = std::collections::HashMap::new();
    let sem = match convert(&root, "0", None, &mut memo) {
        Some(n) => n,
        None => return r#"{"error":"Empty semantic tree"}"#.to_string(),
    };
    match serde_json::to_string(&sem) {
        Ok(s) => bounded_output(s, has_errors),
        Err(e) => format!(r#"{{"error":"Serialisation error: {}"}}"#, e),
    }
}

impl Guest for RubyParser {
    fn get_parser_mode() -> ParserMode {
        ParserMode::FullParse
    }
    fn grammar_id() -> String {
        "ruby".to_string()
    }
    fn detect_language(filename: String, _content: String) -> String {
        let lower = filename.to_lowercase();
        // Exact names, so `NotAGemfile` stays out; `lower` means the names here are lowercase.
        let base = lower.rsplit(['/', '\\']).next().unwrap_or("");
        let is_named = |name: &str| base == name;
        if lower.ends_with(".rb")
            || lower.ends_with(".rake")
            || lower.ends_with(".gemspec")
            || is_named("gemfile")
            || is_named("rakefile")
        {
            "ruby".to_string()
        } else {
            String::new()
        }
    }
    fn preprocess_source(source: String) -> String {
        source
    }
    fn example(_language: String) -> ExamplePair {
        ExamplePair {
            old: "def greet(name)\n  puts \"Hello, \" + name\nend\n\ndef add(a, b)\n  a + b\nend\n".to_string(),
            new: "def greet(name)\n  puts \"Hello, #{name}!\"\nend\n\ndef add(x, y)\n  x + y\nend\n\ndef multiply(x, y)\n  x * y\nend\n".to_string(),
        }
    }
    fn process(input: String, _language: String, _filename: String) -> String {
        process_impl(&input)
    }
    fn trivia_node_types() -> Vec<String> {
        TRIVIA.iter().map(|s| s.to_string()).collect()
    }
    fn language_ids() -> Vec<String> {
        vec!["ruby".to_string()]
    }
    fn language_info() -> Vec<LanguageInfoRecord> {
        language_info_for(Self::language_ids())
    }
    fn priority() -> i32 {
        0
    }
}

export!(RubyParser);

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn compliance_process(source: &str) -> String {
        RubyParser::process(source.to_string(), "ruby".to_string(), String::new())
    }

    fn compliance_detect(filename: &str, content: &str) -> String {
        RubyParser::detect_language(filename.to_string(), content.to_string())
    }

    intentumdiff_plugin_sdk::plugin_compliance_tests! {
        process: compliance_process,
        detect_fn: compliance_detect,
        detect_cases: [
            ("code.rb", "", "ruby"),
            ("notes.unrecognised-extension", "", ""),
        ],
        grammar_id: "ruby",
        language_ids: ["ruby"],
        samples: [
            &RubyParser::example("ruby".to_string()).old,
            &RubyParser::example("ruby".to_string()).new,
        ],
        exported_grammar_id: RubyParser::grammar_id,
        exported_language_ids: RubyParser::language_ids,
    }
    use crate::exports::intentdiff::plugin::parser::Guest;
    use intentumdiff_plugin_sdk::testing as t;

    #[test]
    fn grammar_id_nonempty() {
        assert!(!RubyParser::grammar_id().is_empty());
    }

    #[test]
    fn language_ids_contain_grammar_id() {
        let gid = RubyParser::grammar_id();
        let ids = RubyParser::language_ids();
        assert!(
            ids.contains(&gid),
            "language_ids {:?} must contain {:?}",
            ids,
            gid
        );
    }

    #[test]
    fn detect_language_known_ext() {
        let r = RubyParser::detect_language("test.rb".to_string(), "".to_string());
        assert_eq!(r.as_str(), "ruby");
    }

    #[test]
    fn detect_language_named_files() {
        for name in ["Gemfile", "app/Rakefile", "app\\Gemfile", "x.gemspec", "db.rake"] {
            let r = RubyParser::detect_language(name.to_string(), "".to_string());
            assert_eq!(r.as_str(), "ruby", "{name}");
        }
        for name in ["Gemfile.lock", "NotAGemfile"] {
            let r = RubyParser::detect_language(name.to_string(), "".to_string());
            assert_eq!(r.as_str(), "", "{name}");
        }
    }

    #[test]
    fn detect_language_unknown_ext() {
        let r =
            RubyParser::detect_language("test.xyz_notareal_ext_9z8y".to_string(), "".to_string());
        assert_eq!(r.as_str(), "");
    }

    #[test]
    fn parser_mode_is_full_parse() {
        assert!(matches!(
            RubyParser::get_parser_mode(),
            ParserMode::FullParse
        ));
    }

    #[test]
    fn process_impl_accepts_raw_example_source() {
        let example = RubyParser::example(RubyParser::grammar_id());
        let out = process_impl(&example.old);
        t::assert_valid_json(&out, "process(raw example)");
        assert!(!out.contains("\"error\""), "{out}");
    }
    #[test]
    fn process_impl_empty_returns_valid_json() {
        let out = process_impl("");
        t::assert_valid_json(&out, "process(empty)");
    }

    #[test]
    fn process_impl_whitespace_returns_valid_json() {
        let out = process_impl("   \n  ");
        t::assert_valid_json(&out, "process(whitespace)");
    }
}

#[cfg(test)]
mod depth_limit_tests {
    use super::*;

    fn error_of(out: &str) -> Option<String> {
        // A tree can nest deeper than serde_json reads by default; an envelope never does.
        if !out.starts_with("{\"error\"") {
            return None;
        }
        let v: serde_json::Value = serde_json::from_str(out).expect("valid JSON");
        v.get("error").and_then(|e| e.as_str()).map(str::to_string)
    }

    #[test]
    fn deeply_nested_input_is_an_error_not_a_stack_overflow() {
        for input in ["[".repeat(5_000), "(".repeat(5_000), "{".repeat(5_000), "- ".repeat(5_000), "x\n".repeat(5_000)] {
            let out = process_impl(&input);
            serde_json::from_str::<serde_json::Value>(&out).expect("valid JSON");
        }
        for (open, close) in [("[", "]"), ("(", ")"), ("{", "}")] {
            let balanced = format!("{}{}", open.repeat(5_000), close.repeat(5_000));
            let out = process_impl(&balanced);
            assert!(json_depth(&out) <= MAX_OUTPUT_JSON_DEPTH, "{open}: depth {}", json_depth(&out));
            if let Some(message) = error_of(&out) {
                assert!(!message.is_empty());
            }
        }
    }

    #[test]
    fn long_chains_and_sums_are_read() {
        for (shape, expression) in [
            ("sum", vec!["1"; 151].join(" + ")),
            ("chain", format!("q{}", ".f(1)".repeat(70))),
            ("calls", format!("{}1{}", "f(".repeat(70), ")".repeat(70))),
        ] {
            let source = format!("x = {}\n", expression);
            let out = process_impl(&source);
            assert_eq!(error_of(&out), None, "{shape}");
            assert!(json_depth(&out) > 128, "{shape}: depth {}", json_depth(&out));
        }
    }

    #[test]
    fn a_broken_file_keeps_the_depth_every_reader_takes() {
        let input = format!("{}{}", "(".repeat(256), ")".repeat(256));
        let out = process_impl(&input);
        assert!(json_depth(&out) <= MAX_BROKEN_JSON_DEPTH, "depth {}", json_depth(&out));
    }

    #[test]
    fn a_tree_past_the_limit_is_an_error() {
        let source = format!("x = {}\n", vec!["1"; 2 * MAX_TREE_DEPTH].join(" + "));
        let out = process_impl(&source);
        assert!(error_of(&out).is_some_and(|message| !message.is_empty()));
    }

    #[test]
    fn output_the_host_cannot_read_is_an_error_envelope() {
        let input = format!("{}{}", "[{".repeat(128), "}]".repeat(128));
        let out = process_impl(&input);
        assert!(json_depth(&out) <= MAX_OUTPUT_JSON_DEPTH, "depth {}", json_depth(&out));
    }

    #[test]
    fn json_depth_skips_strings() {
        assert_eq!(json_depth(r#"{"a":["[[[{"]}"#), 2);
        assert_eq!(json_depth(r#"{"a":"\"[["}"#), 1);
    }
}
