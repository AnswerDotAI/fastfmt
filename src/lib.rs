//! fastfmt: rustfmt followed by syntax-aware small-body joining and continuation packing. Meaningful multiline bodies and protected text remain boundaries; accepted edits remove existing breaks until no further compaction is possible.
use ignore::WalkBuilder;
use pulldown_cmark::{Event, Options, Tag, TagEnd};
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{env, fs, iter, thread};
use tree_sitter::{Node, Parser, Tree};

const DEFAULT_WIDTH: usize = 160; // when neither --width nor a rustfmt.toml max_width applies
const COMPACT_WIDTH: usize = 120; // budget for each joined body, and for the call/chain enclosing a joined closure body

fn parse(src: &str) -> Tree {
    let mut p = Parser::new();
    p.set_language(&tree_sitter_rust::LANGUAGE.into()).unwrap();
    p.parse(src, None).unwrap()
}

/// Visit `root` and its descendants in source order, entering a node's children only when `f` returns true.
fn walk<'a>(root: Node<'a>, mut f: impl FnMut(Node<'a>) -> bool) {
    let mut cursor = root.walk();
    loop {
        if f(cursor.node()) && cursor.goto_first_child() { continue; }
        while !cursor.goto_next_sibling() { if !cursor.goto_parent() { return; } }
    }
}

/// Names `path` in an error.
fn in_file<E: Display>(path: &Path) -> impl Fn(E) -> String + '_ { move |e| format!("{}: {e}", path.display()) }

/// Replace each of the nonoverlapping `edits` ranges of `src`.
fn apply(src: &str, mut edits: Vec<(Range<usize>, String)>) -> String {
    edits.sort_by_key(|edit| Reverse(edit.0.start));
    let mut out = src.to_string();
    for (range, text) in edits { out.replace_range(range, &text) }
    out
}

/// The segments of a plain path, excluding whitespace and comments. Generic/qualified types are not plain paths.
fn path_text(node: Node, src: &str) -> Option<String> {
    match node.kind() {
        "scoped_identifier" | "scoped_type_identifier" => {
            let prefix = match node.child_by_field_name("path") { Some(p) => path_text(p, src)?, None => String::new() };
            Some(format!("{prefix}::{}", path_text(node.child_by_field_name("name")?, src)?))
        }
        "identifier" | "type_identifier" | "crate" | "self" | "super" => Some(src[node.byte_range()].to_string()),
        _ => None,
    }
}

/// A mergeable import's header/prefix and members, retaining aliases and nested groups without serializing them.
fn import_parts(node: Node, src: &str) -> Option<(String, String)> {
    if node.kind() != "use_declaration" || src[node.byte_range()].contains('/') { return None; }
    let mut previous = node.prev_named_sibling();
    while let Some(n) = previous {
        if n.kind() == "attribute_item" || n.child_by_field_name("outer").is_some() { return None; }
        if !n.kind().contains("comment") { break; }
        previous = n.prev_named_sibling();
    }
    if node.next_named_sibling().is_some_and(|n| n.kind().contains("comment") && n.start_position().row == node.end_position().row) { return None; }
    let argument = node.child_by_field_name("argument")?;
    let path = if argument.kind() == "use_as_clause" { argument.child_by_field_name("path")? } else { argument };
    let (prefix, members) = match path.kind() {
        "scoped_identifier" => {
            let prefix = match path.child_by_field_name("path") { Some(p) => path_text(p, src)?, None => String::new() };
            let name = path.child_by_field_name("name")?;
            (prefix, src[name.start_byte()..argument.end_byte()].to_string())
        }
        "scoped_use_list" => {
            let prefix = match path.child_by_field_name("path") { Some(p) => path_text(p, src)?, None => String::new() };
            let list = path.child_by_field_name("list")?;
            (prefix, src[list.start_byte() + 1..list.end_byte() - 1].trim().trim_end_matches(',').trim_end().to_string())
        }
        "use_wildcard" => (path_text(path.named_child(0)?, src)?, "*".to_string()),
        _ => return None,
    };
    if members.is_empty() { return None; }
    Some((format!("{}{prefix}::", &src[node.start_byte()..argument.start_byte()]), members))
}

/// Merge adjacent imports with identical prefixes/visibility. Every accepted edit removes at least one use declaration.
pub fn merge_imports(src: &str) -> String {
    let tree = parse(src);
    let mut imports = vec![];
    walk(tree.root_node(), |n| {
        if matches!(n.kind(), "macro_definition" | "token_tree" | "attribute_item" | "inner_attribute_item") { return false; }
        if n.kind() == "use_declaration" { imports.push(n); return false; }
        true
    });
    let mut edits = vec![];
    let mut i = 0;
    while i < imports.len() {
        let first = imports[i];
        i += 1;
        let Some((prefix, mut members)) = import_parts(first, src) else { continue };
        let mut last = first;
        while i < imports.len() {
            let next = imports[i];
            let gap = &src[last.end_byte()..next.start_byte()];
            if !gap.trim().is_empty() || gap.matches('\n').count() > 1 { break; }
            let Some((other_prefix, other_members)) = import_parts(next, src) else { break };
            if other_prefix != prefix { break; }
            members.push_str(&format!(", {other_members}"));
            last = next;
            i += 1;
        }
        if last != first { edits.push((first.start_byte()..last.end_byte(), format!("{prefix}{{{members}}};"))); }
    }
    apply(src, edits)
}

pub struct Import { path: String, name: String }

fn binding_name(path: &str) -> &str { path.rsplit("::").next().unwrap().trim_start_matches("r#") }

/// A newline-separated list of qualified paths. Short-name conflicts depend on where the paths are used.
pub fn import_paths(src: &str) -> Result<Vec<Import>, String> {
    let mut imports: Vec<Import> = vec![];
    for (line, path) in src.lines().enumerate().filter(|(_, p)| !p.trim().is_empty()) {
        let text = format!("use {};", path.trim());
        let tree = parse(&text);
        let argument = tree.root_node().named_child(0).and_then(|n| n.child_by_field_name("argument"));
        let path = argument.filter(|n| {
            n.kind() == "scoped_identifier" && n.child_by_field_name("name").is_some_and(|n| n.kind() == "identifier") && !text[n.byte_range()].contains('/')
        }).and_then(|n| path_text(n, &text)).filter(|_| !tree.root_node().has_error() && tree.root_node().named_child_count() == 1)
            .ok_or_else(|| format!("{}: expected a qualified path", line + 1))?;
        let name = binding_name(&path).to_string();
        if imports.iter().any(|i| i.path == path) { continue; }
        imports.push(Import { path, name });
    }
    Ok(imports)
}

/// Flatten explicit imports, including groups, aliases and `self`; glob imports deliberately remain unresolved.
fn use_bindings<'a>(node: Node<'a>, prefix: &str, src: &str, out: &mut Vec<(String, String, Node<'a>)>) {
    let qualify = |path: &str| if prefix.is_empty() || prefix == "::" { format!("{prefix}{path}") } else { format!("{prefix}::{path}") };
    match node.kind() {
        "use_list" => { for child in node.named_children(&mut node.walk()) { use_bindings(child, prefix, src, out); } }
        "scoped_use_list" => {
            let path = node.child_by_field_name("path").and_then(|n| path_text(n, src)).unwrap_or_default();
            let prefix = if path.is_empty() { "::".to_string() } else { qualify(&path) };
            use_bindings(node.child_by_field_name("list").unwrap(), &prefix, src, out);
        }
        _ => {
            let alias = node.child_by_field_name("alias");
            let target = if alias.is_some() { node.child_by_field_name("path").unwrap() } else { node };
            let Some(path) = path_text(target, src) else { return };
            let path = if path == "self" { prefix.to_string() } else { qualify(&path) };
            let name = binding_name(alias.map(|a| &src[a.byte_range()]).unwrap_or(&path));
            out.push((name.to_string(), path, alias.unwrap_or(node)));
        }
    }
}

/// File roots and inline modules are independent import scopes; macro token trees are not Rust source scopes.
fn path_modules(root: Node) -> Result<Vec<Node>, String> {
    if root.has_error() { return Err("cannot inspect paths in a file with syntax errors".into()); }
    let mut modules = vec![root];
    walk(root, |n| {
        if matches!(n.kind(), "macro_definition" | "token_tree" | "attribute_item" | "inner_attribute_item") { return false; }
        if n.kind() == "mod_item" { if let Some(body) = n.child_by_field_name("body") { modules.push(body); } }
        true
    });
    Ok(modules)
}

/// Visit plain paths within one module. Returning false skips the path's prefixes after accepting a whole-path match.
fn walk_paths<'a>(module: Node<'a>, src: &str, mut f: impl FnMut(Node<'a>, String) -> bool) {
    walk(module, |n| {
        if matches!(
            n.kind(), "mod_item" | "use_declaration" | "macro_definition" | "token_tree" | "attribute_item" | "inner_attribute_item" | "visibility_modifier"
        ) { return false; }
        if matches!(n.kind(), "scoped_identifier" | "scoped_type_identifier") && !src[n.byte_range()].contains('/') {
            if let Some(path) = path_text(n, src) { return f(n, path); }
        }
        true
    });
}

fn module_bindings<'a>(module: Node<'a>, src: &str) -> Vec<(String, String, Node<'a>)> {
    let mut bindings = vec![];
    for item in module.named_children(&mut module.walk()) {
        if item.kind() == "use_declaration" {
            use_bindings(item.child_by_field_name("argument").unwrap(), "", src, &mut bindings);
        } else if item.kind() != "macro_definition" {
            if let Some(name) = item.child_by_field_name("alias").or_else(|| item.child_by_field_name("name")) {
                bindings.push((binding_name(&src[name.byte_range()]).to_string(), String::new(), name));
            }
        }
    }
    bindings
}

fn import_conflict<'a>(path: &str, bindings: &[(String, String, Node<'a>)]) -> Option<Node<'a>> {
    let name = binding_name(path);
    bindings.iter().find(|(bound, target, _)| bound == name && target != path).map(|(_, _, node)| *node)
}

/// Explicit, syntax-only refactoring. The caller is responsible for resolution, cfgs, shadowing and trait lookup effects.
pub fn shorten_paths(src: &str, imports: &[Import]) -> Result<String, String> {
    let tree = parse(src);
    let mut edits = vec![];
    for module in path_modules(tree.root_node())? {
        let mut used = vec![None; imports.len()];
        walk_paths(module, src, |n, path| {
            if let Some(i) = imports.iter().position(|i| i.path == path) {
                let name = imports[i].path.rsplit("::").next().unwrap();
                edits.push((n.byte_range(), name.to_string()));
                used[i].get_or_insert(n);
                return false;
            }
            true
        });
        let bindings = module_bindings(module, src);
        let mut added = String::new();
        let mut requested = HashMap::new();
        for (import, node) in imports.iter().zip(used) {
            let Some(node) = node else { continue };
            if let Some(previous) = requested.insert(&import.name, &import.path) {
                let pos = node.start_position();
                return Err(format!("{}:{}: {} and {previous} both bind `{}` in this module", pos.row + 1, pos.column + 1, import.path, import.name));
            }
            if let Some(node) = import_conflict(&import.path, &bindings) {
                let pos = node.start_position();
                return Err(format!("{}:{}: `{}` conflicts with requested import `{}`", pos.row + 1, pos.column + 1, import.name, import.path));
            }
            let existing = bindings.iter().any(|(name, path, _)| name == &import.name && path == &import.path);
            if !existing { added.push_str(&format!("use {};\n", import.path)); }
        }
        if !added.is_empty() {
            // Leave inner docs/attributes first, and keep outer docs/attributes attached to their item.
            let first = module.named_children(&mut module.walk()).find(|n| {
                !matches!(n.kind(), "shebang" | "inner_attribute_item") && !(n.kind().contains("comment") && n.child_by_field_name("outer").is_none())
            }).unwrap();
            edits.push((first.start_byte()..first.start_byte(), added));
        }
    }
    Ok(apply(src, edits))
}

/// How often one file uses a path that could be imported, with the place of its first use and of anything that already binds the name.
struct FileUses { file: PathBuf, uses: usize, modules: usize, example: String, conflict: Option<String> }

/// Types import directly; qualified free-function calls suggest their parent module, never an associated method.
fn candidate_path<'a>(node: Node, path: &'a str) -> Option<&'a str> {
    let type_name = |name: &str| {
        let name = binding_name(name);
        !name.contains('_') && name.chars().next().is_some_and(char::is_uppercase)
    };
    let mut segments = path.rsplit("::");
    let name = segments.next().unwrap();
    let typed_prefix = segments.any(type_name);
    if type_name(name) && !typed_prefix { return Some(path); }
    if typed_prefix { return None; }
    let target = node.parent().filter(|n| n.kind() == "generic_function").unwrap_or(node);
    let call = target.parent()?;
    if call.kind() != "call_expression" || call.child_by_field_name("function") != Some(target) { return None; }
    let prefix = path.rsplit_once("::")?.0;
    prefix.trim_start_matches("::").contains("::").then_some(prefix)
}

fn collect_candidates(file: &Path, candidates: &mut HashMap<String, Vec<FileUses>>) -> Result<(), String> {
    let src = &fs::read_to_string(file).map_err(in_file(file))?;
    let tree = parse(src);
    let location = |node: Node| {
        let pos = node.start_position();
        format!("{}:{}:{}", file.display(), pos.row + 1, pos.column + 1)
    };
    for module in path_modules(tree.root_node()).map_err(in_file(file))? {
        let bindings = module_bindings(module, src);
        let mut counts = HashMap::new();
        walk_paths(module, src, |node, path| {
            if let Some(path) = candidate_path(node, &path) {
                let count = counts.entry(path.to_string()).or_insert((0, node));
                count.0 += 1;
                return false;
            }
            true
        });
        for (path, (uses, node)) in counts {
            let conflict = import_conflict(&path, &bindings).map(location);
            let files = candidates.entry(path).or_default();
            if files.last().is_none_or(|last| last.file != file) {
                files.push(FileUses { file: file.into(), uses: 0, modules: 0, example: location(node), conflict: None });
            }
            let last = files.last_mut().unwrap();
            last.uses += uses;
            last.modules += 1;
            last.conflict = last.conflict.take().or(conflict);
        }
    }
    Ok(())
}

fn print_candidates(files: &[PathBuf], json: bool) -> Result<(), String> {
    let mut candidates = HashMap::new();
    for file in files { collect_candidates(file, &mut candidates)?; }
    candidates.retain(|_, files| files.iter().any(|f| f.uses > 1));
    let mut names = HashMap::new();
    for path in candidates.keys() { *names.entry(binding_name(path)).or_insert(0) += 1; }
    let shared = |path: &str| names[binding_name(path)] > 1;
    let uses = |files: &[FileUses]| files.iter().map(|f| f.uses).sum::<usize>();
    let modules = |files: &[FileUses]| files.iter().map(|f| f.modules).sum::<usize>();
    let max_file = |files: &[FileUses]| files.iter().map(|f| f.uses).max();
    let mut rows: Vec<_> = candidates.iter().collect();
    rows.sort_by_key(|(path, files)| (Reverse(uses(files)), *path));
    if json {
        let output: Vec<_> = rows.iter().map(|(path, files)| {
            let locations: Vec<_> = files.iter()
                .map(|f| json!({"file": f.file, "uses": f.uses, "modules": f.modules, "example": f.example, "conflict": f.conflict})).collect();
            json!({"path": path, "uses": uses(files), "modules": modules(files), "max_file": max_file(files), "files": locations, "shared_name": shared(path)})
        }).collect();
        println!("{}", serde_json::to_string_pretty(&output).unwrap());
        return Ok(());
    }
    let width = rows.iter().map(|(path, _)| path.chars().count()).fold(4, usize::max);
    println!("uses  modules  max/file  {:width$}  files (uses)", "path");
    for (path, files) in rows {
        let locations: Vec<_> = files.iter().map(|f| {
            let conflict = f.conflict.as_ref().map_or(String::new(), |at| format!(" [conflict: {at}]"));
            format!("{} ({}){conflict}", f.example, f.uses)
        }).collect();
        let note = if shared(path) { " [shared short name]" } else { "" };
        println!("{:>4}  {:>7}  {:>8}  {path:width$}  {}{note}", uses(files), modules(files), max_file(files).unwrap(), locations.join(", "));
    }
    Ok(())
}

fn line_start(src: &str, pos: usize) -> usize { src[..pos].rfind('\n').map_or(0, |p| p + 1) }

/// The position of the newline ending the line containing `pos`, or the end of `src`.
fn line_end(src: &str, pos: usize) -> usize { src[pos..].find('\n').map_or(src.len(), |p| pos + p) }

fn last_line(text: &str) -> &str { &text[line_start(text, text.len())..] }

fn indent_width(line: &str) -> usize { line.len() - line.trim_start().len() }

fn one_row(node: Node) -> bool { node.start_position().row == node.end_position().row }

fn terminated(statement: Node) -> bool { statement.child(statement.child_count() - 1).is_some_and(|n| n.kind() == ";") }

/// Whether `node` is an expression or literal syntax node.
fn is_expression(node: Node) -> bool {
    let language = node.language();
    ["_expression", "_literal"].iter().any(|kind| language.subtypes_for_supertype(language.id_for_node_kind(kind, true)).contains(&node.kind_id()))
}

/// Whether a final block child is an expression rather than a terminated statement or item.
fn is_tail_expression(node: Node) -> bool {
    if node.kind() == "expression_statement" { !terminated(node) && node.named_child(0).is_some_and(is_expression) } else { is_expression(node) }
}

/// Whether a final block child is `break`, `continue` or `return` as a terminated statement.
fn is_exit(node: Node) -> bool {
    node.kind() == "expression_statement"
        && node.named_child(0).is_some_and(|n| matches!(n.kind(), "break_expression" | "continue_expression" | "return_expression"))
}

/// Whether `node` is an if/else chain in statement position, whose `else` `format_elses` puts on its own line.
fn else_statement(node: Node) -> bool { node.kind() == "if_expression" && node.child_by_field_name("alternative").is_some() && statement_if(node) }

/// How a candidate compacts: a `Body` joins whole, a `List` packs inside its outer breaks, and a `Run` packs throughout.
#[derive(PartialEq)]
enum Shape { Body, List, Run }

/// How `node` may compact, or None when it never does.
fn shape(node: Node) -> Option<Shape> {
    let body = |limit: usize| (node.named_child_count() <= limit).then_some(Shape::Body);
    match node.kind() {
        "block" if node.named_child(0).and_then(|n| n.named_child(0)).is_some_and(else_statement) => None,
        "block" => body(if node.named_child(1).is_some_and(|n| is_tail_expression(n) || is_exit(n)) { 2 } else { 1 }), "declaration_list" => body(1),
        "token_tree" if simple_macro_body(node) => Some(Shape::Body),
        "token_tree" => (node.child(0).is_some_and(|n| n.kind() != "{") && node.children(&mut node.walk()).any(|n| n.kind() == ",")).then_some(Shape::List),
        "field_declaration_list" | "use_list" | "array_expression" | "enum_variant_list" | "match_block" => Some(Shape::List),
        "function_item" | "function_signature_item" | "impl_item" | "struct_item" | "use_declaration" | "parameters" | "arguments" => Some(Shape::Run),
        _ => is_expression(node).then_some(Shape::Run)
    }
}

/// Opaque macro arms can join only without nested token groups or multiple terminated statements.
fn simple_macro_body(node: Node) -> bool {
    if node.child(0).is_none_or(|n| n.kind() != "{") || node.prev_sibling().is_none_or(|n| n.kind() != "=>") { return false; }
    let mut cursor = node.walk();
    let mut semicolons = 0;
    for child in node.children(&mut cursor) {
        if matches!(child.kind(), "token_tree" | "token_repetition") { return false; }
        semicolons += usize::from(child.kind() == ";");
    }
    semicolons <= 1
}

fn multiline_body(node: Node, src: &str) -> bool {
    matches!(
        node.kind(),
        "block" | "match_block" | "field_declaration_list" | "enum_variant_list" | "declaration_list" | "array_expression" | "use_list" | "token_tree"
    ) && src[node.byte_range()].contains('\n')
}

/// Whether `comma` ends its list, so that joining the lines can drop it. The comma of a one-element tuple stays.
fn optional_comma(comma: Node) -> bool {
    let Some(parent) = comma.parent() else { return false };
    let next = match parent.kind() {
        "match_arm" | "where_clause" => comma.next_sibling().or_else(|| parent.next_sibling()),
        "arguments" | "parameters" | "use_list" | "field_declaration_list" | "field_initializer_list" | "enum_variant_list" => comma.next_sibling(),
        "tuple_expression" if parent.named_child(1).is_some_and(is_expression) => comma.next_sibling(), _ => None
    };
    next.is_some_and(|n| matches!(n.kind(), ")" | "]" | "}" | "block" | "declaration_list"))
}

/// One syntax scan supplies both small-body joining and continuation packing.
struct Layout<'a> {
    node: Node<'a>, src: &'a str, prefix: &'a str, suffix: &'a str, tight: bool, islands: Vec<Node<'a>>, protected: Vec<Node<'a>>, commas: Vec<usize>,
    openings: Vec<usize>
}

impl<'a> Layout<'a> {
    fn new(node: Node<'a>, src: &'a str) -> Self {
        let (start, end) = (node.start_byte(), node.end_byte());
        let mut layout = Self { node, src, prefix: &src[line_start(src, start)..start], suffix: &src[end..line_end(src, end)],
            tight: matches!(node.kind(), "use_declaration" | "use_list"), islands: vec![], protected: vec![], commas: vec![], openings: vec![] };
        walk(node, |n| {
            if n != node && multiline_body(n, src) && layout.islands.last().is_none_or(|b| b.end_byte() <= n.start_byte()) { layout.islands.push(n); }
            if n.kind().contains("comment") { layout.protected.push(n); return false; }
            if n.child_count() == 0 && src[n.byte_range()].contains('\n') { layout.protected.push(n); }
            if matches!(n.kind(), "parameters" | "arguments") && src.as_bytes().get(n.start_byte() + 1) == Some(&b'\n') {
                layout.openings.push(n.start_byte() + 1);
            }
            if n.kind() == "," && optional_comma(n) { layout.commas.push(n.start_byte()); }
            true
        });
        layout
    }

    /// Remove only optional syntax commas; opaque macro groups retain every token.
    fn text(&self, range: Range<usize>) -> String {
        let mut text = self.src[range.clone()].to_string();
        for &pos in self.commas.iter().rev() { if range.contains(&pos) { text.remove(pos - range.start); } }
        text
    }

    /// Pack `range` onto `out`, keeping an argument/parameter opening break in it when the rest cannot follow on the current line.
    fn pack(&self, range: Range<usize>, out: &mut String, width: usize, suffix: &str) {
        let commented_fields = self.node.kind() == "field_declaration_list" && !self.protected.is_empty();
        let text = if commented_fields { self.src[range.clone()].to_string() } else { self.text(range.clone()) } + suffix;
        let line = |pos: usize| self.src[range.start..pos].matches('\n').count();
        let opening = self.openings.iter().find(|p| range.contains(p)).filter(|_| last_line(out).len() + self.flatten(&text).len() > width);
        let mut kept: Vec<_> = opening.map(|&p| line(p) + 1).into_iter().collect();
        if commented_fields {
            for comment in self.protected.iter().filter(|n| range.contains(&n.start_byte())) {
                kept.extend(line(comment.start_byte())..=line(comment.end_byte()) + usize::from(comment.end_position().column != 0));
            }
        }
        pack_lines(&text, out, width, self.tight, &kept);
    }

    fn flatten(&self, text: &str) -> String {
        let mut out = String::new();
        pack_lines(text, &mut out, usize::MAX, self.tight, &[]);
        out
    }

    fn flat(&self) -> String { self.flatten(&self.text(self.node.byte_range())) }

    fn fits(&self, text: &str, width: usize) -> bool { self.prefix.len() + text.len() + self.suffix.len() <= width }
}

/// Greedily erase existing continuation breaks, never introducing a breakpoint or splitting a token. The lines numbered in `kept` stay on their own.
fn pack_lines(text: &str, out: &mut String, width: usize, tight_braces: bool, kept: &[usize]) {
    let lines: Vec<_> = text.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        if i == 0 { out.push_str(line); continue; }
        let trimmed = line.trim_start();
        // An attribute goes only where the line that it applies to can follow it.
        let mut len = trimmed.len();
        for pair in lines[i..].windows(2).take_while(|pair| pair[0].trim_start().starts_with("#[") && pair[0].ends_with(']')) {
            len += 1 + pair[1].trim_start().len();
        }
        let space = !trimmed.starts_with(['.', ',', ';', '?', ')', ']']) && !out.ends_with(['(', '['])
            && !(tight_braces && (out.ends_with('{') || trimmed.starts_with('}'))) || out.ends_with(',') && trimmed.starts_with("..");
        if !kept.contains(&i) && last_line(out).len() + usize::from(space) + len <= width {
            if space { out.push(' '); }
            out.push_str(trimmed);
        } else {
            out.push('\n');
            out.push_str(line);
        }
    }
}

/// The enclosing call/chain, including outer calls and expression wrappers but not the containing statement or block.
fn call_context(mut node: Node) -> Node {
    let mut context = node;
    while let Some(parent) = node.parent() {
        if matches!(parent.kind(), "block" | "let_declaration" | "expression_statement") { break; }
        if parent.kind() == "call_expression" { context = parent; }
        node = parent;
    }
    context
}

/// Whether a closure body's enclosing call/chain fits the compact width; other nodes always pass.
fn closure_fits(node: Node, src: &str, width: usize) -> bool {
    if node.kind() != "block" || node.parent().is_none_or(|p| p.kind() != "closure_expression") { return true; }
    let context = Layout::new(call_context(node), src);
    context.protected.is_empty() && context.fits(&context.flat(), width.min(COMPACT_WIDTH))
}

fn reindent(body: &str, old: usize, new: usize, out: &mut String) {
    if new == old { out.push_str(body); return; }
    let (from, to) = (" ".repeat(old), " ".repeat(new));
    let mut parts = body.split_inclusive('\n');
    out.push_str(parts.next().unwrap_or(""));
    for line in parts {
        let Some(rest) = line.strip_prefix(&from) else { out.push_str(line); continue; };
        if !matches!(rest, "\n" | "\r\n") { out.push_str(&to); }
        out.push_str(rest);
    }
    if body.ends_with('\n') { out.push_str(&to); }
}

/// `node` with existing breaks removed around preserved multiline islands, or None when no break can go.
fn compacted(node: Node, src: &str, width: usize) -> Option<String> {
    let text = &src[node.byte_range()];
    if !text.contains('\n') { return None; }
    let shape = shape(node)?;
    let layout = Layout::new(node, src);
    let in_island = |n: &Node| layout.islands.iter().any(|island| island.byte_range().contains(&n.start_byte()));
    let field_comment = |n: &Node| node.kind() == "field_declaration_list" && n.kind().contains("comment");
    if !layout.protected.iter().all(|n| field_comment(n) || in_island(n)) { return None; }
    let flat = (layout.protected.is_empty() && layout.islands.is_empty()).then(|| layout.flat()).filter(|flat| layout.fits(flat, width));
    if shape == Shape::Body { return flat.filter(|flat| flat.len() <= COMPACT_WIDTH && closure_fits(node, src, width)); }
    if flat.is_some() && node.kind() != "token_tree" { return flat; }
    if matches!(node.kind(), "match_block" | "enum_variant_list") && !layout.islands.is_empty() { return None; }
    // A list keeps its first and last lines.
    let (mut start, end, suffix) = if shape == Shape::List {
        let (first, last) = (text.find('\n')?, text.rfind('\n')?);
        if first == last { return None; }
        (node.start_byte() + first + 1, node.start_byte() + last, "")
    } else { (node.start_byte(), node.end_byte(), layout.suffix) };
    let mut out = layout.prefix.to_string() + &src[node.start_byte()..start];
    for island in &layout.islands {
        // An island that crosses a list's first or last line can't stay intact.
        if island.start_byte() < start || island.end_byte() > end { return None; }
        layout.pack(start..island.start_byte() + 1, &mut out, width, "");
        let close = island.end_byte() - 1;
        let old = indent_width(&src[line_start(src, close)..close]);
        let new = if island.parent().is_some_and(|p| p.kind().ends_with("_item")) { old } else { indent_width(last_line(&out)) };
        if new != old && layout.protected.iter().any(|p| island.byte_range().contains(&p.start_byte())) { return None; }
        reindent(&src[island.start_byte() + 1..close], old, new, &mut out);
        start = close;
    }
    layout.pack(start..end, &mut out, width, suffix);
    out.truncate(out.len() - suffix.len());
    let out = out[layout.prefix.len()..].to_string() + &src[end..node.end_byte()];
    // Strict newline removal makes the fixpoint monotonic; indentation-only edits are declined.
    (out.matches('\n').count() < text.matches('\n').count()).then_some(out)
}

/// Apply nonoverlapping top-down candidates; their children are reconsidered in later rounds.
fn compact_round(src: &str, width: usize) -> String {
    let tree = parse(src);
    let mut edits = vec![];
    walk(tree.root_node(), |n| {
        let Some(text) = compacted(n, src, width) else { return true };
        edits.push((n.byte_range(), text));
        false
    });
    apply(src, edits)
}

fn statement_if(node: Node) -> bool {
    let mut cur = node;
    while let Some(parent) = cur.parent() {
        if parent.kind() == "expression_statement" { return parent.next_named_sibling().is_some() || terminated(parent); }
        if parent.kind() != "if_expression" { return false; }
        cur = parent;
    }
    false
}

/// Separate compact branch runs, keeping multiline branch braces attached to their else.
fn format_elses(src: &str, width: usize) -> String {
    let tree = parse(src);
    let mut edits = vec![];
    walk(tree.root_node(), |n| {
        if n.kind() != "if_expression" || n.parent().is_some_and(|p| p.kind() == "else_clause") { return true; }
        let statement = statement_if(n);
        if !statement && one_row(n) && n.end_position().column + line_end(src, n.end_byte()) - n.end_byte() <= width { return true; }
        let indent = " ".repeat(if statement { n.start_position().column } else { indent_width(&src[line_start(src, n.start_byte())..n.start_byte()]) });
        let mut branch = n;
        while let Some(consequence) = branch.child_by_field_name("consequence") {
            let Some(alternative) = branch.child_by_field_name("alternative") else { break };
            let Some(next) = alternative.named_child(0) else { break };
            let gap = consequence.end_byte()..alternative.start_byte();
            let separate = one_row(consequence) && !(next.kind() == "block" && !one_row(next));
            if src[gap.clone()].trim().is_empty() {
                let replacement = if separate { format!("\n{indent}") } else { " ".into() };
                if src[gap.clone()] != replacement { edits.push((gap, replacement)); }
            }
            if next.kind() != "if_expression" { break; }
            branch = next;
        }
        true
    });
    apply(src, edits)
}

fn attr_decl(node: Node) -> bool {
    matches!(
        node.kind(), "use_declaration" | "extern_crate_declaration" | "const_item" | "static_item" | "type_item" | "associated_type" | "function_signature_item"
            | "let_declaration" | "field_declaration" | "enum_variant"
    ) || node.kind() == "mod_item" && node.child_by_field_name("body").is_none()
}

/// Join contiguous single-line outer attributes onto a following single-line bodyless declaration when the line fits `width`.
fn join_attrs(src: &str, width: usize) -> String {
    let tree = parse(src);
    let mut edits = vec![];
    walk(tree.root_node(), |n| {
        if matches!(n.kind(), "macro_definition" | "token_tree") { return false; }
        if !attr_decl(n) || !one_row(n) { return true; }
        let is_attribute = |n: &Node| n.kind() == "attribute_item";
        let above = iter::successors(n.prev_named_sibling(), Node::prev_named_sibling);
        let mut parts: Vec<_> = above.take_while(|p| is_attribute(p) || p.kind().contains("comment")).collect();
        while parts.pop_if(|p| !is_attribute(p)).is_some() {}
        // Leave attributes that have a comment among them.
        if parts.is_empty() || !parts.iter().all(|p| is_attribute(p) && one_row(*p)) { return false; }
        let range = parts[parts.len() - 1].start_byte()..n.start_byte();
        let indent = &src[line_start(src, range.start)..range.start];
        let joined: String = parts.iter().rev().map(|p| format!("{} ", &src[p.byte_range()])).collect();
        let blank_line = src[range.clone()].matches('\n').count() > parts.len();
        let len = indent.len() + joined.len() + line_end(src, n.end_byte()) - n.start_byte();
        if indent.trim().is_empty() && !blank_line && len <= width { edits.push((range, joined)); }
        false
    });
    apply(src, edits)
}

pub fn compact(src: &str, width: usize) -> String {
    let mut cur = src.to_string();
    loop {
        let next = compact_round(&cur, width);
        if next == cur { break; }
        cur = next;
    }
    join_attrs(&format_elses(&cur, width), width)
}

struct CommentLine<'a> { start: usize, body: usize, end: usize, prefix: &'a str }

/// Source ranges covering soft breaks and the following comment/container prefixes.
fn comment_joins(src: &str, lines: &[CommentLine]) -> Vec<std::ops::Range<usize>> {
    let mut markdown = String::new();
    let mut offsets = vec![];
    for line in lines {
        offsets.push(markdown.len());
        markdown.push_str(&src[line.body..line.end]);
        markdown.push('\n');
    }
    let options = Options::ENABLE_TABLES | Options::ENABLE_FOOTNOTES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut edits = vec![];
    let mut quotes = 0;
    let mut heading = false;
    for (event, range) in pulldown_cmark::Parser::new_ext(&markdown, options).into_offset_iter() {
        match event {
            Event::Start(Tag::BlockQuote(_)) => quotes += 1,
            Event::End(TagEnd::BlockQuote(_)) => quotes -= 1,
            Event::Start(Tag::Heading { .. }) => heading = true,
            Event::End(TagEnd::Heading(_)) => heading = false,
            Event::SoftBreak if !heading => {
                let i = offsets.partition_point(|&offset| offset <= range.start) - 1;
                let line = &lines[i];
                let next = &lines[i + 1];
                let start = line.body + src[line.body..line.end].trim_end_matches([' ', '\t']).len();
                let mut content = &src[next.body..next.end];
                for _ in 0..quotes {
                    content = content.trim_start_matches([' ', '\t']);
                    let Some(rest) = content.strip_prefix('>') else { break };
                    content = rest;
                }
                content = content.trim_start_matches([' ', '\t']);
                edits.push(start..next.end - content.len());
            }
            _ => {}
        }
    }
    edits
}

/// Join Markdown prose in consecutive standalone comments with matching indentation and markers.
pub fn join_comment_lines(src: &str) -> String {
    let tree = parse(src);
    let mut comments = vec![];
    walk(tree.root_node(), |node| {
        if node.kind() != "line_comment" { return node.kind() != "block_comment"; }
        let start = line_start(src, node.start_byte());
        if !src[start..node.start_byte()].trim().is_empty() { return false; }
        let end = line_end(src, node.start_byte());
        let end = end - usize::from(src[..end].ends_with('\r'));
        let marker = if node.child_by_field_name("outer").is_some() || node.child_by_field_name("inner").is_some() { 3 } else { 2 };
        let prefix_end = node.start_byte() + marker;
        let body = prefix_end + usize::from(src[prefix_end..end].starts_with(' '));
        comments.push(CommentLine { start, body, end, prefix: &src[start..prefix_end] });
        false
    });
    let mut edits = vec![];
    let mut start = 0;
    while start < comments.len() {
        let mut end = start + 1;
        while end < comments.len() && comments[end].prefix == comments[start].prefix
            && matches!(&src[comments[end - 1].end..comments[end].start], "\n" | "\r\n") { end += 1; }
        if end - start > 1 { edits.extend(comment_joins(src, &comments[start..end])); }
        start = end;
    }
    apply(src, edits.into_iter().map(|range| (range, " ".to_string())).collect())
}

/// Merge imports after rustfmt's ordering, rerunning rustfmt for group layout until no imports merge, then compact.
pub fn fastfmt(src: &str, edition: &str, width: usize, join_comments: bool) -> Result<String, String> {
    let mut input = src.to_string();
    loop {
        let mut child = Command::new("rustfmt").args([
            "--edition", edition, "--emit", "stdout", "--config",
            &format!("max_width={width},use_small_heuristics=Max,use_field_init_shorthand=true,disable_all_formatting=false"),
        ]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("failed to run rustfmt: {e}"))?;
        child.stdin.take().unwrap().write_all(input.as_bytes()).map_err(|e| e.to_string())?;
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        if !out.status.success() { return Err(String::from_utf8_lossy(&out.stderr).into_owned()); }
        let formatted = String::from_utf8_lossy(&out.stdout);
        let merged = merge_imports(&formatted);
        if merged != formatted { input = merged; continue; }
        let out = compact(&formatted, width);
        return Ok(if join_comments { join_comment_lines(&out) } else { out });
    }
}

fn toml_entry(line: &str, key: &str) -> Option<(usize, usize)> {
    let eq = line.find('=').filter(|&eq| line[..eq].trim() == key)?;
    let end = line[eq + 1..].find('#').map_or(line.len(), |i| eq + 1 + i);
    Some((eq + 1, end))
}

fn toml_value<'a>(src: &'a str, key: &str) -> Option<&'a str> { src.lines().find_map(|line| toml_entry(line, key).map(|(s, e)| line[s..e].trim())) }

#[derive(Clone)]
struct Config { edition: String, join_comments: bool }

impl Default for Config { fn default() -> Self { Self { edition: "2021".into(), join_comments: false } } }

fn join_comments_setting(metadata: &Value, default: bool) -> Result<bool, String> {
    let setting = &metadata["fastfmt"]["join_comments"];
    if setting.is_null() { Ok(default) } else { setting.as_bool().ok_or("fastfmt.join_comments must be a boolean".into()) }
}

/// The nearest directory at or above `path` that holds a `Cargo.toml`.
fn package_dir(path: &Path) -> Option<&Path> { path.ancestors().find(|p| p.join("Cargo.toml").is_file()) }

/// Let Cargo resolve editions and metadata, caching every package in its response.
fn config_for(canon: &Path, configs: &mut HashMap<PathBuf, Config>) -> Result<Config, String> {
    let Some(dir) = package_dir(canon) else { return Ok(Config::default()) };
    let manifest = dir.join("Cargo.toml");
    if let Some(config) = configs.get(&manifest) { return Ok(config.clone()); }
    let out = Command::new("cargo").args(["metadata", "--no-deps", "--offline", "--format-version", "1", "--manifest-path"]).arg(&manifest).output()
        .map_err(|e| format!("failed to run cargo metadata: {e}"))?;
    if !out.status.success() { return Err(String::from_utf8_lossy(&out.stderr).into_owned()); }
    let metadata: Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("invalid cargo metadata: {e}"))?;
    let workspace = Config { join_comments: join_comments_setting(&metadata["metadata"], false)?, ..Config::default() };
    for package in metadata["packages"].as_array().into_iter().flatten() {
        let manifest = Path::new(package["manifest_path"].as_str().unwrap()).canonicalize().map_err(|e| e.to_string())?;
        let join_comments = join_comments_setting(&package["metadata"], workspace.join_comments)?;
        configs.insert(manifest, Config { edition: package["edition"].as_str().unwrap().into(), join_comments });
    }
    // A virtual workspace manifest owns no package: this is a standalone file.
    Ok(configs.entry(manifest).or_insert(workspace).clone())
}

pub fn guarded_config(src: &str) -> String {
    let mut offset = 0;
    for part in src.split_inclusive('\n') {
        let line = part.trim_end_matches(['\r', '\n']);
        if let Some((start, end)) = toml_entry(line, "disable_all_formatting") {
            let replacement = if end < line.len() { " true " } else { " true" };
            let mut out = src.to_string();
            out.replace_range(offset + start..offset + end, replacement);
            return out;
        }
        offset += part.len();
    }
    let mut out = src.to_string();
    if !out.is_empty() && !out.ends_with('\n') { out.push('\n') }
    out.push_str("disable_all_formatting = true\n");
    out
}

/// The `rustfmt.toml` that rustfmt reads for `canon`'s package, searching up to the repository root, or a new one in the package directory.
fn config_path(canon: &Path) -> PathBuf {
    let dir = canon.parent().unwrap();
    let package = package_dir(dir).unwrap_or(dir);
    let repo = package.ancestors().find(|p| p.join(".git").exists()).unwrap_or(package);
    let mut configs = package.ancestors().take_while(|p| p.starts_with(repo)).map(|p| p.join("rustfmt.toml"));
    configs.find(|p| p.is_file()).unwrap_or_else(|| package.join("rustfmt.toml"))
}

/// Ensure ordinary rustfmt is disabled for each target project. Returns paths which needed an update; in check mode they are reported but left untouched.
fn guard_rustfmt(mut configs: Vec<PathBuf>, check: bool) -> Result<Vec<PathBuf>, String> {
    configs.sort();
    configs.dedup();
    let mut dirty = vec![];
    for path in configs {
        if ignored(&path)? { continue; }
        let old = match fs::read_to_string(&path) {
            Ok(s) => s, Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(), Err(e) => return Err(in_file(&path)(e))
        };
        let new = guarded_config(&old);
        if new == old { continue; }
        dirty.push(path.clone());
        if !check { fs::write(&path, new).map_err(in_file(&path))? }
    }
    Ok(dirty)
}

fn ignore_root(path: &Path) -> &Path { path.ancestors().find(|p| p.join(".git").exists()).unwrap_or_else(|| path.ancestors().last().unwrap()) }

/// Walk roots bypass ignore rules, so check explicit targets and prospective configs separately.
fn ignored(path: &Path) -> Result<bool, String> {
    let cwd = env::current_dir().map_err(|e| e.to_string())?;
    let mut matcher = WalkBuilder::new(ignore_root(&cwd)).build_matchers().remove(0);
    let relative = if let Some(relative) = matcher.normalize(path) { relative } else {
        let path = std::path::absolute(path).map_err(|e| e.to_string())?;
        matcher = WalkBuilder::new(ignore_root(&path)).build_matchers().remove(0);
        matcher.normalize(&path).ok_or_else(|| format!("invalid path: {}", path.display()))?
    };
    if relative.components().any(|part| part.as_os_str() == "target") { return Ok(true); }
    let (matched, error) = matcher.matched_with_errors(relative, path.is_dir());
    if let Some(error) = error { return Err(error.to_string()); }
    Ok(matched.is_ignore())
}

fn rs_files(path: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    if ignored(path)? { return Ok(()); }
    for entry in WalkBuilder::new(path).filter_entry(|entry| entry.file_name() != "target").build() {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.file_type().is_some_and(|kind| kind.is_file()) && entry.path().extension().is_some_and(|e| e == "rs") { out.push(entry.into_path()); }
    }
    Ok(())
}

const USAGE: &str = "usage: cargo fastfmt [--check] [--width N] [PATH ...]
       cargo fastfmt shorten IMPORTS_FILE [--check] [--width N] [PATH ...]
       cargo fastfmt candidates [--json] [PATH ...]";

/// Apply `f` to each item on all cores, since most of the time goes to one rustfmt process per file. Results keep their order.
fn parallel<'a, T: Sync, R: Send>(items: &'a [T], f: impl Fn(&'a T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let threads = thread::available_parallelism().map_or(1, usize::from).min(items.len());
    let work = || {
        iter::from_fn(|| {
            let i = next.fetch_add(1, Ordering::Relaxed);
            items.get(i).map(|item| (i, f(item)))
        }).collect::<Vec<_>>()
    };
    let mut out: Vec<_> = thread::scope(|scope| {
        let workers: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();
        workers.into_iter().flat_map(|worker| worker.join().unwrap()).collect()
    });
    out.sort_by_key(|(i, _)| *i);
    out.into_iter().map(|(_, result)| result).collect()
}

pub fn run() -> Result<i32, String> {
    let mut args = env::args().skip(1).peekable();
    args.next_if_eq("fastfmt"); // invoked as `cargo fastfmt`
    let mode = args.next_if(|a| matches!(a.as_str(), "shorten" | "candidates")).unwrap_or_default();
    let (mut check, mut json, mut width) = (false, false, None);
    let mut paths: Vec<PathBuf> = vec![];
    while let Some(a) = args.next() {
        match a.as_str() {
            "-h" | "--help" => { println!("{USAGE}"); return Ok(0); }
            "--json" if mode == "candidates" => json = true,
            "--check" if mode != "candidates" => check = true,
            "--width" if mode != "candidates" => {
                width = Some(args.next().and_then(|w| w.parse().ok()).filter(|w| *w > 0).ok_or("--width requires a positive integer")?);
            }
            a if a.starts_with('-') => return Err(USAGE.into()),
            _ => paths.push(a.into()),
        }
    }
    let imports = if mode == "shorten" {
        if paths.is_empty() { return Err(USAGE.into()); }
        let file = paths.remove(0);
        let src = fs::read_to_string(&file).map_err(in_file(&file))?;
        Some(import_paths(&src).map_err(|e| format!("{}:{e}", file.display()))?)
    } else { None };
    if paths.is_empty() { paths.push(".".into()) }
    let mut raw = vec![];
    for path in &paths { rs_files(path, &mut raw)?; }
    raw.sort();
    let (mut seen, mut files) = (HashSet::new(), vec![]);
    for f in raw { let canon = f.canonicalize().map_err(in_file(&f))?; if seen.insert(canon.clone()) { files.push((f, canon)); } }
    if mode == "candidates" { print_candidates(&files.into_iter().map(|(f, _)| f).collect::<Vec<_>>(), json)?; return Ok(0); }
    let (mut configs, mut widths) = (HashMap::new(), HashMap::new());
    let jobs = files.iter().map(|(f, canon)| {
        let config = config_for(canon, &mut configs).map_err(|e| format!("{}:{e}", f.display()))?;
        let cfg_path = config_path(canon);
        let w = width.unwrap_or_else(|| {
            *widths.entry(cfg_path.clone())
                .or_insert_with(|| fs::read_to_string(&cfg_path).ok().and_then(|s| toml_value(&s, "max_width")?.parse().ok()).unwrap_or(DEFAULT_WIDTH))
        });
        Ok((f, config, w, cfg_path))
    }).collect::<Result<Vec<_>, String>>()?;
    let plans = parallel(&jobs, |(f, config, w, _)| {
        let src = fs::read_to_string(f).map_err(in_file(f))?;
        let input = match &imports { Some(imports) => shorten_paths(&src, imports), None => Ok(src.clone()) };
        let new = input.and_then(|input| fastfmt(&input, &config.edition, *w, config.join_comments)).map_err(|e| format!("{}:{e}", f.display()))?;
        Ok((new != src).then_some((f, new)))
    });
    let changes: Vec<_> = plans.into_iter().filter_map(Result::transpose).collect::<Result<_, String>>()?;
    // Plan every source edit before writing anything: a collision or parse error must not leave a partial refactor.
    let dirty_configs = guard_rustfmt(jobs.iter().map(|(_, _, _, p)| p.clone()).collect(), check)?;
    if check && (!changes.is_empty() || !dirty_configs.is_empty()) {
        for f in dirty_configs { println!("would update {}", f.display()) }
        for (f, _) in changes { println!("would reformat {}", f.display()) }
        return Ok(1);
    }
    for (f, new) in changes { fs::write(f, new).map_err(in_file(f))?; }
    Ok(0)
}
