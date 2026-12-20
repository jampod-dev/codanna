//! Vue single-file component parser
//!
//! A `.vue` file holds several languages. The Vue grammar parses the file's
//! structure (`<template>`, `<script>`, `<style>` blocks, elements, directives,
//! interpolations) but leaves each block's contents as opaque `raw_text`.
//!
//! - Script blocks are handed to [`TypeScriptParser`] (TypeScript is a superset
//!   of JavaScript, so `lang="js"` and no `lang` work too), and every range it
//!   reports is shifted from block coordinates back to file coordinates.
//! - The file itself becomes a `Module` symbol named after the file
//!   (`UserCard.vue` -> `UserCard`), so `import UserCard from './UserCard.vue'`
//!   resolves to it.
//! - Template references belong to that component symbol: component tags
//!   become `Uses`, and calls in directive values and interpolations become
//!   `Calls`. Script calls outside any named function (most of
//!   `<script setup>`) are attributed to it as well.

use crate::parsing::method_call::MethodCall;
use crate::parsing::typescript::TypeScriptParser;
use crate::parsing::{
    Import, Language, LanguageParser, NodeTracker, NodeTrackingState, OwnedRelationship,
};
use crate::symbol::ScopeContext;
use crate::types::SymbolCounter;
use crate::{FileId, Range, RelationKind, Symbol, SymbolKind, Visibility};
use std::any::Any;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tree_sitter::{Node, Parser, Point, Tree};

/// Name used for the component symbol when no file path is known
const FALLBACK_COMPONENT_NAME: &str = "Component";

/// Vue built-in elements, which are never user components
const BUILT_IN_TAGS: &[&str] = &[
    "Component",
    "KeepAlive",
    "Slot",
    "Suspense",
    "Teleport",
    "Template",
    "Transition",
    "TransitionGroup",
];

/// Script `lang` values the TypeScript grammar can read
const SCRIPT_LANGS: &[&str] = &["js", "jsx", "ts", "tsx", "mjs", "cjs", "mts", "cts"];

/// Vue grammar node kinds this parser handles (audit tracking)
const HANDLED_NODE_KINDS: &[&str] = &[
    "document",
    "template_element",
    "script_element",
    "style_element",
    "element",
    "start_tag",
    "self_closing_tag",
    "tag_name",
    "attribute",
    "attribute_name",
    "attribute_value",
    "quoted_attribute_value",
    "directive_attribute",
    "directive_name",
    "directive_value",
    "interpolation",
    "raw_text",
    "comment",
];

/// Where a script block's text sits in the SFC
struct ScriptBlock {
    start_byte: usize,
    end_byte: usize,
    /// Position of the block's first byte
    origin: Point,
}

/// How a template expression is parsed
enum ExpressionForm {
    /// A single expression (`:prop`, `v-if`, `{{ }}`): parsed parenthesised
    /// so object literals are not read as blocks
    Expression,
    /// Inline statements (`@click="a(); b()"`)
    Statements,
}

pub struct VueParser {
    /// Vue grammar: the SFC structure
    parser: Parser,
    /// Symbols and relationships inside script blocks
    script_parser: TypeScriptParser,
    /// TSX grammar over script text, to find calls the TypeScript parser
    /// leaves without a caller
    script_tree_parser: Parser,
    /// TypeScript grammar over template expressions (no JSX, so `a < b`
    /// stays a comparison)
    expression_parser: Parser,
    /// File being parsed; names the component symbol
    source_path: Option<PathBuf>,
    node_tracker: NodeTrackingState,
}

impl VueParser {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            parser: new_parser(tree_sitter_vue_next::LANGUAGE.into(), "Vue")?,
            script_parser: TypeScriptParser::new()?,
            script_tree_parser: new_parser(tree_sitter_typescript::LANGUAGE_TSX.into(), "TSX")?,
            expression_parser: new_parser(
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
                "TypeScript",
            )?,
            source_path: None,
            node_tracker: NodeTrackingState::new(),
        })
    }

    /// Name of the component this file defines
    fn component_name(&self) -> String {
        self.source_path
            .as_deref()
            .and_then(component_name_from_path)
            .unwrap_or_else(|| FALLBACK_COMPONENT_NAME.to_string())
    }

    fn parse_sfc(&mut self, code: &str) -> Option<Tree> {
        self.parser.parse(code, None)
    }

    /// Script blocks of `code`, or none if it does not parse
    fn script_blocks_of(&mut self, code: &str) -> Vec<ScriptBlock> {
        let Some(tree) = self.parse_sfc(code) else {
            return Vec::new();
        };
        script_blocks(tree.root_node(), code)
    }

    fn component_symbol(
        &self,
        root: Node,
        code: &str,
        file_id: FileId,
        counter: &mut SymbolCounter,
    ) -> Symbol {
        let symbol = Symbol::new(
            counter.next_id(),
            self.component_name(),
            SymbolKind::Module,
            file_id,
            node_range(root),
        )
        .with_signature(block_signature(root, code))
        .with_visibility(Visibility::Public)
        .with_scope(ScopeContext::Module);

        let Some(doc) = leading_comment(root, code) else {
            return symbol;
        };
        symbol.with_doc(doc)
    }

    fn register_sfc_nodes(&mut self, root: Node) {
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if HANDLED_NODE_KINDS.contains(&node.kind()) {
                self.register_handled_node(node.kind(), node.kind_id());
            }
            let mut cursor = node.walk();
            stack.extend(node.children(&mut cursor));
        }
    }

    /// Run a zero-copy `find_*` over every script block, shifting the ranges
    /// it reports into file coordinates
    fn find_in_scripts<'a>(
        &mut self,
        code: &'a str,
        find: impl Fn(&mut TypeScriptParser, &'a str) -> Vec<(&'a str, &'a str, Range)>,
    ) -> Vec<(&'a str, &'a str, Range)> {
        let mut found = Vec::new();
        for block in self.script_blocks_of(code) {
            let script = &code[block.start_byte..block.end_byte];
            let shifted = find(&mut self.script_parser, script)
                .into_iter()
                .map(|(from, to, range)| (from, to, shift_range(range, block.origin)));
            found.extend(shifted);
        }
        found
    }

    /// Calls in a script block that the TypeScript parser reports without a
    /// caller (top-level code, anonymous callbacks), in file coordinates
    fn unattributed_script_calls(&mut self, script: &str, origin: Point) -> Vec<(String, Range)> {
        let plain = self
            .script_parser
            .find_calls(script)
            .into_iter()
            .map(|(_, _, range)| range);
        let methods = self
            .script_parser
            .find_method_calls(script)
            .into_iter()
            .map(|call| call.range);
        let attributed: HashSet<(u32, u16)> = plain
            .chain(methods)
            .map(|range| (range.start_line, range.start_column))
            .collect();

        let Some(tree) = self.script_tree_parser.parse(script, None) else {
            return Vec::new();
        };
        call_sites(tree.root_node(), script)
            .into_iter()
            .filter(|(_, range)| !attributed.contains(&(range.start_line, range.start_column)))
            .map(|(callee, range)| (callee.to_string(), shift_range(range, origin)))
            .collect()
    }

    /// Calls made from the template, in file coordinates
    fn template_calls(&mut self, root: Node, code: &str) -> Vec<(String, Range)> {
        let mut calls = Vec::new();
        let mut stack = template_elements(root);
        while let Some(node) = stack.pop() {
            if node.kind() == "interpolation" {
                if let Some(raw) = first_child_of_kind(node, "raw_text") {
                    let text = &code[raw.byte_range()];
                    let found = self.expression_calls(
                        text,
                        raw.start_position(),
                        ExpressionForm::Expression,
                    );
                    calls.extend(found);
                }
            }
            if node.kind() == "directive_attribute" {
                calls.extend(self.directive_calls(node, code));
            }
            let mut cursor = node.walk();
            stack.extend(node.named_children(&mut cursor));
        }
        calls
    }

    /// Calls in one directive's value
    fn directive_calls(&mut self, directive: Node, code: &str) -> Vec<(String, Range)> {
        let Some(value) = value_node(directive) else {
            return Vec::new();
        };
        let text = &code[value.byte_range()];
        let origin = value.start_position();
        let kind = directive_kind(directive, code);

        // Slot props are a destructuring pattern, not an expression
        if kind == "v-slot" {
            return Vec::new();
        }

        // `item in items`: only the iterable is an expression
        if kind == "v-for" {
            let Some(offset) = iterable_offset(text) else {
                return Vec::new();
            };
            let iterable_origin = advance(origin, &text[..offset]);
            return self.expression_calls(
                &text[offset..],
                iterable_origin,
                ExpressionForm::Expression,
            );
        }

        // `@click="save"` names the handler: a call to `save`
        let trimmed = text.trim();
        if kind == "v-on" && is_member_path(trimmed) {
            return vec![(trimmed.to_string(), node_range(value))];
        }

        if kind == "v-on" {
            return self.expression_calls(text, origin, ExpressionForm::Statements);
        }

        self.expression_calls(text, origin, ExpressionForm::Expression)
    }

    /// Calls in a template expression starting at `origin` in the file
    fn expression_calls(
        &mut self,
        text: &str,
        origin: Point,
        form: ExpressionForm,
    ) -> Vec<(String, Range)> {
        let wrapped;
        let (source, origin) = match form {
            ExpressionForm::Statements => (text, origin),
            ExpressionForm::Expression => {
                wrapped = format!("({text})");
                // The opening parenthesis sits one column before `text`
                let column = origin.column.saturating_sub(1);
                (wrapped.as_str(), Point::new(origin.row, column))
            }
        };

        let Some(tree) = self.expression_parser.parse(source, None) else {
            return Vec::new();
        };
        call_sites(tree.root_node(), source)
            .into_iter()
            .map(|(callee, range)| (callee.to_string(), shift_range(range, origin)))
            .collect()
    }
}

impl NodeTracker for VueParser {
    fn get_handled_nodes(&self) -> &HashSet<crate::parsing::HandledNode> {
        self.node_tracker.get_handled_nodes()
    }

    fn register_handled_node(&mut self, node_kind: &str, node_id: u16) {
        self.node_tracker.register_handled_node(node_kind, node_id);
    }
}

impl LanguageParser for VueParser {
    fn parse(
        &mut self,
        code: &str,
        file_id: FileId,
        symbol_counter: &mut SymbolCounter,
    ) -> Vec<Symbol> {
        let Some(tree) = self.parse_sfc(code) else {
            tracing::warn!("[vue] failed to parse {:?}", self.source_path);
            return Vec::new();
        };
        let root = tree.root_node();
        self.register_sfc_nodes(root);

        let mut symbols = vec![self.component_symbol(root, code, file_id, symbol_counter)];
        for block in script_blocks(root, code) {
            let script = &code[block.start_byte..block.end_byte];
            let script_symbols = self.script_parser.parse(script, file_id, symbol_counter);
            symbols.extend(script_symbols.into_iter().map(|mut symbol| {
                symbol.range = shift_range(symbol.range, block.origin);
                symbol
            }));
        }
        symbols
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn extract_doc_comment(&self, node: &Node, code: &str) -> Option<String> {
        self.script_parser.extract_doc_comment(node, code)
    }

    fn find_calls<'a>(&mut self, code: &'a str) -> Vec<(&'a str, &'a str, Range)> {
        self.find_in_scripts(code, |parser, script| parser.find_calls(script))
    }

    fn find_method_calls(&mut self, code: &str) -> Vec<MethodCall> {
        let Some(tree) = self.parse_sfc(code) else {
            return Vec::new();
        };
        let root = tree.root_node();

        let mut calls = Vec::new();
        let mut component_calls = Vec::new();
        for block in script_blocks(root, code) {
            let script = &code[block.start_byte..block.end_byte];
            for mut call in self.script_parser.find_method_calls(script) {
                call.range = shift_range(call.range, block.origin);
                call.caller_range = call.caller_range.map(|r| shift_range(r, block.origin));
                calls.push(call);
            }
            component_calls.extend(self.unattributed_script_calls(script, block.origin));
        }
        component_calls.extend(self.template_calls(root, code));

        let component = self.component_name();
        let component_range = node_range(root);
        calls.extend(
            component_calls
                .iter()
                .map(|(callee, range)| component_call(&component, component_range, callee, *range)),
        );
        calls
    }

    fn find_implementations<'a>(&mut self, code: &'a str) -> Vec<(&'a str, &'a str, Range)> {
        self.find_in_scripts(code, |parser, script| parser.find_implementations(script))
    }

    fn find_extends<'a>(&mut self, code: &'a str) -> Vec<(&'a str, &'a str, Range)> {
        self.find_in_scripts(code, |parser, script| parser.find_extends(script))
    }

    fn find_uses<'a>(&mut self, code: &'a str) -> Vec<(&'a str, &'a str, Range)> {
        self.find_in_scripts(code, |parser, script| parser.find_uses(script))
    }

    fn find_defines<'a>(&mut self, code: &'a str) -> Vec<(&'a str, &'a str, Range)> {
        self.find_in_scripts(code, |parser, script| parser.find_defines(script))
    }

    fn find_imports(&mut self, code: &str, file_id: FileId) -> Vec<Import> {
        let mut imports = Vec::new();
        for block in self.script_blocks_of(code) {
            let script = &code[block.start_byte..block.end_byte];
            imports.extend(self.script_parser.find_imports(script, file_id));
        }
        imports
    }

    fn language(&self) -> Language {
        Language::Vue
    }

    fn find_variable_types<'a>(&mut self, code: &'a str) -> Vec<(&'a str, &'a str, Range)> {
        self.find_in_scripts(code, |parser, script| parser.find_variable_types(script))
    }

    fn find_this_barrier_spans(&mut self, code: &str) -> Vec<Range> {
        let mut spans = Vec::new();
        for block in self.script_blocks_of(code) {
            let script = &code[block.start_byte..block.end_byte];
            let shifted = self
                .script_parser
                .find_this_barrier_spans(script)
                .into_iter()
                .map(|range| shift_range(range, block.origin));
            spans.extend(shifted);
        }
        spans
    }

    fn set_source_path(&mut self, path: &Path) {
        self.source_path = Some(path.to_path_buf());
    }

    fn find_owned_relationships(&mut self, code: &str) -> Vec<OwnedRelationship> {
        let Some(tree) = self.parse_sfc(code) else {
            return Vec::new();
        };
        let root = tree.root_node();
        let component = self.component_name();
        let from_range = node_range(root);

        template_components(root, code)
            .into_iter()
            .map(|(to_name, to_range)| OwnedRelationship {
                from_name: component.clone(),
                from_range,
                to_name,
                to_range,
                kind: RelationKind::Uses,
            })
            .collect()
    }
}

fn new_parser(language: tree_sitter::Language, name: &str) -> Result<Parser, String> {
    let mut parser = Parser::new();
    parser
        .set_language(&language)
        .map_err(|e| format!("Failed to set {name} language: {e}"))?;
    Ok(parser)
}

/// Component name for a `.vue` path: the PascalCased file stem, or the
/// directory name for `index.vue`
pub(crate) fn component_name_from_path(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let base = if stem == "index" {
        path.parent()?.file_name()?.to_str()?
    } else {
        stem
    };
    let name = pascal_case(base);
    if name.is_empty() {
        return None;
    }
    Some(name)
}

/// `user-card`, `user_card` or `userCard` -> `UserCard`
pub(crate) fn pascal_case(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            let first = chars.next().map(|c| c.to_uppercase().to_string());
            first.unwrap_or_default() + chars.as_str()
        })
        .collect()
}

/// Component a template tag refers to, if it is not an HTML element or a
/// Vue built-in: `<UserCard>` and `<user-card>` both give `UserCard`
pub(crate) fn component_for_tag(tag: &str) -> Option<String> {
    let is_pascal = tag.chars().next().is_some_and(char::is_uppercase);
    if !is_pascal && !tag.contains('-') {
        return None;
    }
    let name = if is_pascal {
        tag.to_string()
    } else {
        pascal_case(tag)
    };
    if BUILT_IN_TAGS.contains(&name.as_str()) {
        return None;
    }
    Some(name)
}

/// Components the template uses: custom tags, and `<component :is="Name">`
/// when the binding is a plain name
fn template_components(root: Node, code: &str) -> Vec<(String, Range)> {
    let mut components = Vec::new();
    let mut stack = template_elements(root);
    while let Some(node) = stack.pop() {
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));

        if node.kind() != "start_tag" && node.kind() != "self_closing_tag" {
            continue;
        }
        let Some(tag_name) = first_child_of_kind(node, "tag_name") else {
            continue;
        };
        if let Some(name) = component_for_tag(&code[tag_name.byte_range()]) {
            components.push((name, node_range(node)));
        }
        if let Some(bound) = dynamic_component(node, code) {
            components.push(bound);
        }
    }
    components
}

/// `:is="UserCard"` on a tag: the bound name and its range
fn dynamic_component(tag: Node, code: &str) -> Option<(String, Range)> {
    let mut cursor = tag.walk();
    let directives: Vec<Node> = tag
        .named_children(&mut cursor)
        .filter(|child| child.kind() == "directive_attribute")
        .collect();
    let is_binding = directives.into_iter().find(|directive| {
        directive_kind(*directive, code) == "v-bind"
            && first_child_of_kind(*directive, "directive_value")
                .is_some_and(|argument| &code[argument.byte_range()] == "is")
    })?;
    let value = value_node(is_binding)?;
    let name = code[value.byte_range()].trim();
    if !is_member_path(name) {
        return None;
    }
    Some((name.to_string(), node_range(value)))
}

/// Top-level `<template>` blocks
fn template_elements(root: Node) -> Vec<Node> {
    let mut cursor = root.walk();
    root.named_children(&mut cursor)
        .filter(|child| child.kind() == "template_element")
        .collect()
}

/// Script blocks in a language the TypeScript grammar reads
fn script_blocks(root: Node, code: &str) -> Vec<ScriptBlock> {
    let mut cursor = root.walk();
    let elements: Vec<Node> = root
        .named_children(&mut cursor)
        .filter(|child| child.kind() == "script_element")
        .collect();

    elements
        .into_iter()
        .filter(|element| is_supported_script(*element, code))
        .filter_map(|element| {
            let raw = first_child_of_kind(element, "raw_text")?;
            Some(ScriptBlock {
                start_byte: raw.start_byte(),
                end_byte: raw.end_byte(),
                origin: raw.start_position(),
            })
        })
        .collect()
}

fn is_supported_script(element: Node, code: &str) -> bool {
    let Some(lang) = start_tag_attribute(element, code, "lang") else {
        return true;
    };
    SCRIPT_LANGS.contains(&lang.to_ascii_lowercase().as_str())
}

/// Value of a plain attribute on a block's start tag: `lang="ts"` gives
/// `ts`, a bare `setup` gives an empty string
fn start_tag_attribute<'a>(element: Node, code: &'a str, name: &str) -> Option<&'a str> {
    let start_tag = first_child_of_kind(element, "start_tag")?;
    let mut cursor = start_tag.walk();
    let attributes: Vec<Node> = start_tag
        .named_children(&mut cursor)
        .filter(|child| child.kind() == "attribute")
        .collect();
    let attribute = attributes.into_iter().find(|attribute| {
        first_child_of_kind(*attribute, "attribute_name")
            .is_some_and(|attribute_name| &code[attribute_name.byte_range()] == name)
    })?;
    let value = value_node(attribute).map_or("", |value| &code[value.byte_range()]);
    Some(value)
}

/// The value node of an attribute or directive, quoted or not
fn value_node(attribute: Node) -> Option<Node> {
    if let Some(quoted) = first_child_of_kind(attribute, "quoted_attribute_value") {
        return first_child_of_kind(quoted, "attribute_value");
    }
    first_child_of_kind(attribute, "attribute_value")
}

/// Directive name with shorthands expanded: `:x` is `v-bind`, `@x` is
/// `v-on`, `#x` is `v-slot`
fn directive_kind<'a>(directive: Node, code: &'a str) -> &'a str {
    if let Some(name) = first_child_of_kind(directive, "directive_name") {
        return &code[name.byte_range()];
    }
    let Some(prefix) = directive.child(0) else {
        return "";
    };
    match prefix.kind() {
        ":" | "." => "v-bind",
        "@" => "v-on",
        "#" => "v-slot",
        _ => "",
    }
}

/// Byte offset of the iterable in a `v-for` value (`item in items`)
fn iterable_offset(text: &str) -> Option<usize> {
    [" in ", " of "]
        .iter()
        .filter_map(|separator| text.find(separator).map(|i| i + separator.len()))
        .min()
}

/// `name` or `a.b.c`: a reference rather than an expression to evaluate
fn is_member_path(text: &str) -> bool {
    if text.is_empty() || text.starts_with(|c: char| c.is_ascii_digit()) {
        return false;
    }
    text.split('.').all(|part| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
    })
}

/// Call expressions under `root` with a plain or member callee:
/// (callee text, call range)
fn call_sites<'a>(root: Node, source: &'a str) -> Vec<(&'a str, Range)> {
    let mut sites = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));

        if node.kind() != "call_expression" {
            continue;
        }
        let Some(callee) = node.child_by_field_name("function") else {
            continue;
        };
        if matches!(callee.kind(), "identifier" | "member_expression") {
            sites.push((&source[callee.byte_range()], node_range(node)));
        }
    }
    sites
}

/// A call made by the component: `a.b.save` calls `save` on `a.b`
fn component_call(
    component: &str,
    component_range: Range,
    callee: &str,
    range: Range,
) -> MethodCall {
    let Some((receiver, method)) = callee.rsplit_once('.') else {
        return MethodCall::new(component, callee, range).with_caller_range(component_range);
    };
    let call = MethodCall::new(component, method, range)
        .with_receiver(receiver)
        .with_caller_range(component_range);
    if receiver.chars().next().is_some_and(char::is_uppercase) {
        return call.static_method();
    }
    call
}

/// Start tags of the top-level blocks: `<template> <script setup lang="ts">`
fn block_signature(root: Node, code: &str) -> String {
    let mut cursor = root.walk();
    let blocks: Vec<Node> = root
        .named_children(&mut cursor)
        .filter(|child| {
            matches!(
                child.kind(),
                "template_element" | "script_element" | "style_element"
            )
        })
        .collect();
    blocks
        .into_iter()
        .filter_map(|block| first_child_of_kind(block, "start_tag"))
        .map(|start_tag| &code[start_tag.byte_range()])
        .collect::<Vec<_>>()
        .join(" ")
}

/// The last HTML comment before the first block, without its delimiters
fn leading_comment(root: Node, code: &str) -> Option<String> {
    let mut cursor = root.walk();
    let leading: Vec<Node> = root
        .named_children(&mut cursor)
        .take_while(|child| child.kind() == "comment")
        .collect();
    let comment = leading.last()?;
    let text = code[comment.byte_range()]
        .trim_start_matches("<!--")
        .trim_end_matches("-->")
        .trim();
    if text.is_empty() {
        return None;
    }
    Some(text.to_string())
}

fn first_child_of_kind<'tree>(node: Node<'tree>, kind: &str) -> Option<Node<'tree>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .find(|child| child.kind() == kind)
}

fn node_range(node: Node) -> Range {
    let start = node.start_position();
    let end = node.end_position();
    Range::new(
        start.row as u32,
        start.column as u16,
        end.row as u32,
        end.column as u16,
    )
}

/// Move a range reported relative to a block starting at `origin` into
/// file coordinates: lines shift by the origin row, and columns on the
/// block's first line by the origin column
fn shift_range(range: Range, origin: Point) -> Range {
    let (start_line, start_column) = shift_position(range.start_line, range.start_column, origin);
    let (end_line, end_column) = shift_position(range.end_line, range.end_column, origin);
    Range::new(start_line, start_column, end_line, end_column)
}

fn shift_position(line: u32, column: u16, origin: Point) -> (u32, u16) {
    if line > 0 {
        return (line + origin.row as u32, column);
    }
    (
        origin.row as u32,
        column.saturating_add(origin.column as u16),
    )
}

/// Position just past `text` when it starts at `origin`
fn advance(origin: Point, text: &str) -> Point {
    let Some(last_newline) = text.rfind('\n') else {
        return Point::new(origin.row, origin.column + text.len());
    };
    let rows = text.matches('\n').count();
    Point::new(origin.row + rows, text.len() - last_newline - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SFC: &str = r#"<!-- Shows one user -->
<template>
    <div :class="{ active: isActive }">
        <UserCard v-for="user in visibleUsers()" :key="user.id" @select="handleSelect" />
        <user-avatar :src="avatarUrl(user)" />
        <component :is="ProfilePanel" />
        <p>{{ formatName(user.name) }}</p>
        <button @click="store.save(); track('save')">Save</button>
        <template #footer="{ close }"><slot /></template>
    </div>
</template>

<script setup lang="ts">
import { ref } from 'vue';
import UserCard from './UserCard.vue';
import ProfilePanel from '@/components/ProfilePanel.vue';

const isActive = ref(false);
onMounted(() => load());

function handleSelect(user: User) {
    track('select');
}
</script>

<style scoped>
.active { color: red; }
</style>
"#;

    fn parser_for(path: &str) -> VueParser {
        let mut parser = VueParser::new().unwrap();
        parser.set_source_path(Path::new(path));
        parser
    }

    fn line_of(code: &str, needle: &str) -> u32 {
        code.lines().position(|line| line.contains(needle)).unwrap() as u32
    }

    #[test]
    fn component_name_comes_from_the_file() {
        assert_eq!(
            component_name_from_path(Path::new("src/UserCard.vue")),
            Some("UserCard".to_string())
        );
        assert_eq!(
            component_name_from_path(Path::new("src/user-card.vue")),
            Some("UserCard".to_string())
        );
        assert_eq!(
            component_name_from_path(Path::new("src/Settings/index.vue")),
            Some("Settings".to_string())
        );
    }

    #[test]
    fn tags_map_to_components() {
        assert_eq!(component_for_tag("UserCard"), Some("UserCard".to_string()));
        assert_eq!(component_for_tag("user-card"), Some("UserCard".to_string()));
        assert_eq!(component_for_tag("div"), None);
        assert_eq!(component_for_tag("transition-group"), None);
        assert_eq!(component_for_tag("KeepAlive"), None);
    }

    #[test]
    fn parse_emits_component_and_shifted_script_symbols() {
        let mut parser = parser_for("src/components/UserList.vue");
        let mut counter = SymbolCounter::new();
        let symbols = parser.parse(SFC, FileId::new(1).unwrap(), &mut counter);

        let component = symbols.iter().find(|s| &*s.name == "UserList").unwrap();
        assert_eq!(component.kind, SymbolKind::Module);
        assert_eq!(component.visibility, Visibility::Public);
        assert_eq!(component.doc_comment.as_deref(), Some("Shows one user"));
        assert!(
            component
                .signature
                .as_deref()
                .unwrap()
                .contains("<script setup lang=\"ts\">")
        );

        let handler = symbols.iter().find(|s| &*s.name == "handleSelect").unwrap();
        assert_eq!(handler.kind, SymbolKind::Function);
        assert_eq!(
            handler.range.start_line,
            line_of(SFC, "function handleSelect")
        );
        assert_eq!(handler.range.start_column, 0);
    }

    #[test]
    fn imports_come_from_script_blocks() {
        let mut parser = parser_for("src/components/UserList.vue");
        let imports = parser.find_imports(SFC, FileId::new(1).unwrap());
        let paths: Vec<&str> = imports.iter().map(|i| i.path.as_str()).collect();
        assert!(paths.contains(&"./UserCard.vue"));
        assert!(paths.contains(&"@/components/ProfilePanel.vue"));
        assert!(paths.contains(&"vue"));
    }

    #[test]
    fn template_components_are_used_by_the_component() {
        let mut parser = parser_for("src/components/UserList.vue");
        let uses = parser.find_owned_relationships(SFC);
        let names: Vec<&str> = uses.iter().map(|u| u.to_name.as_str()).collect();

        assert!(names.contains(&"UserCard"));
        assert!(names.contains(&"UserAvatar"));
        assert!(names.contains(&"ProfilePanel"));
        assert!(
            !names
                .iter()
                .any(|n| matches!(*n, "Div" | "Slot" | "Template" | "Component"))
        );
        assert!(
            uses.iter()
                .all(|u| u.from_name == "UserList" && u.kind == RelationKind::Uses)
        );

        let card = uses.iter().find(|u| u.to_name == "UserCard").unwrap();
        assert_eq!(card.to_range.start_line, line_of(SFC, "<UserCard"));
    }

    #[test]
    fn template_and_top_level_calls_belong_to_the_component() {
        let mut parser = parser_for("src/components/UserList.vue");
        let calls = parser.find_method_calls(SFC);
        let from_component: Vec<(&str, Option<&str>)> = calls
            .iter()
            .filter(|c| c.caller == "UserList")
            .map(|c| (c.method_name.as_str(), c.receiver.as_deref()))
            .collect();

        for expected in [
            ("visibleUsers", None),
            ("handleSelect", None),
            ("avatarUrl", None),
            ("formatName", None),
            ("save", Some("store")),
            ("track", None),
            ("ref", None),
            ("onMounted", None),
            ("load", None),
        ] {
            assert!(
                from_component.contains(&expected),
                "missing {expected:?} in {from_component:?}"
            );
        }

        // A call inside a named function is the function's, not the component's
        let select_line = line_of(SFC, "track('select')");
        assert!(
            !calls
                .iter()
                .any(|c| c.caller == "UserList" && c.range.start_line == select_line)
        );

        let format = calls
            .iter()
            .find(|c| c.method_name == "formatName")
            .unwrap();
        let line = line_of(SFC, "formatName(");
        let column = SFC
            .lines()
            .nth(line as usize)
            .unwrap()
            .find("formatName(")
            .unwrap();
        assert_eq!(format.range.start_line, line);
        assert_eq!(format.range.start_column as usize, column);
    }

    #[test]
    fn script_calls_inside_functions_are_shifted() {
        let mut parser = parser_for("src/components/UserList.vue");
        let calls = parser.find_calls(SFC);
        let (caller, _, range) = calls
            .iter()
            .find(|(_, callee, _)| *callee == "track")
            .unwrap();
        assert_eq!(*caller, "handleSelect");
        assert_eq!(range.start_line, line_of(SFC, "track('select')"));
    }

    #[test]
    fn options_api_and_plain_script_parse() {
        let code = r#"<template><Child @done="finish" /></template>
<script>
import Child from './Child.vue';
export default {
    components: { Child },
    methods: {
        finish() { this.notify(); }
    }
};
</script>
"#;
        let mut parser = parser_for("src/Parent.vue");
        let mut counter = SymbolCounter::new();
        let symbols = parser.parse(code, FileId::new(1).unwrap(), &mut counter);
        assert!(symbols.iter().any(|s| &*s.name == "Parent"));

        let imports = parser.find_imports(code, FileId::new(1).unwrap());
        assert!(imports.iter().any(|i| i.path == "./Child.vue"));

        let uses = parser.find_owned_relationships(code);
        assert!(uses.iter().any(|u| u.to_name == "Child"));
    }

    #[test]
    fn destructured_composable_calls_belong_to_the_component() {
        let code = "<template><span>{{ itemCount }}</span></template>\n<script setup lang=\"ts\">\nconst { itemCount } = useCart();\nconst customer = useCustomer();\n</script>\n";
        let mut parser = parser_for("app/components/top-nav.vue");
        let calls = parser.find_method_calls(code);
        let names: Vec<(&str, &str)> = calls
            .iter()
            .map(|c| (c.caller.as_str(), c.method_name.as_str()))
            .collect();
        assert!(names.contains(&("TopNav", "useCart")), "{names:?}");
        assert!(names.contains(&("TopNav", "useCustomer")), "{names:?}");
    }

    #[test]
    fn unsupported_script_languages_are_skipped() {
        let code = "<script lang=\"coffee\">\nfoo = -> bar()\n</script>\n";
        let mut parser = parser_for("src/Legacy.vue");
        let mut counter = SymbolCounter::new();
        let symbols = parser.parse(code, FileId::new(1).unwrap(), &mut counter);
        assert_eq!(symbols.len(), 1);
        assert_eq!(&*symbols[0].name, "Legacy");
    }
}
