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
use crate::parsing::vue::channels::{self, ScanScope, component_channel};
use crate::parsing::{
    Import, Language, LanguageParser, NodeTracker, NodeTrackingState, OwnedRelationship,
};
use crate::symbol::ScopeContext;
use crate::types::SymbolCounter;
use crate::{FileId, Range, RelationKind, Symbol, SymbolKind, Visibility};
use std::any::Any;
use std::collections::{HashMap, HashSet};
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

/// Native HTML and SVG elements, which Vue never resolves as components
/// (the lists Vue's compiler checks with `isHTMLTag` / `isSVGTag`)
const NATIVE_TAGS: &[&str] = &[
    // HTML
    "a",
    "abbr",
    "address",
    "area",
    "article",
    "aside",
    "audio",
    "b",
    "base",
    "bdi",
    "bdo",
    "big",
    "blockquote",
    "body",
    "br",
    "button",
    "canvas",
    "caption",
    "center",
    "cite",
    "code",
    "col",
    "colgroup",
    "data",
    "datalist",
    "dd",
    "del",
    "details",
    "dfn",
    "dialog",
    "div",
    "dl",
    "dt",
    "em",
    "embed",
    "fieldset",
    "figcaption",
    "figure",
    "font",
    "footer",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "header",
    "hgroup",
    "hr",
    "html",
    "i",
    "iframe",
    "img",
    "input",
    "ins",
    "kbd",
    "label",
    "legend",
    "li",
    "link",
    "main",
    "map",
    "mark",
    "marquee",
    "menu",
    "meta",
    "meter",
    "nav",
    "noscript",
    "object",
    "ol",
    "optgroup",
    "option",
    "output",
    "p",
    "param",
    "picture",
    "pre",
    "progress",
    "q",
    "rp",
    "rt",
    "ruby",
    "s",
    "samp",
    "script",
    "search",
    "section",
    "select",
    "small",
    "source",
    "span",
    "strike",
    "strong",
    "style",
    "sub",
    "summary",
    "sup",
    "table",
    "tbody",
    "td",
    "textarea",
    "tfoot",
    "th",
    "thead",
    "time",
    "title",
    "tr",
    "track",
    "tt",
    "u",
    "ul",
    "var",
    "video",
    "wbr",
    // SVG and MathML
    "animate",
    "animateMotion",
    "animateTransform",
    "circle",
    "clipPath",
    "defs",
    "desc",
    "ellipse",
    "feBlend",
    "feColorMatrix",
    "feComponentTransfer",
    "feComposite",
    "feConvolveMatrix",
    "feDiffuseLighting",
    "feDisplacementMap",
    "feDistantLight",
    "feDropShadow",
    "feFlood",
    "feFuncA",
    "feFuncB",
    "feFuncG",
    "feFuncR",
    "feGaussianBlur",
    "feImage",
    "feMerge",
    "feMergeNode",
    "feMorphology",
    "feOffset",
    "fePointLight",
    "feSpecularLighting",
    "feSpotLight",
    "feTile",
    "feTurbulence",
    "filter",
    "foreignObject",
    "g",
    "image",
    "line",
    "linearGradient",
    "marker",
    "mask",
    "math",
    "metadata",
    "mpath",
    "path",
    "pattern",
    "polygon",
    "polyline",
    "radialGradient",
    "rect",
    "set",
    "stop",
    "svg",
    "switch",
    "symbol",
    "text",
    "textPath",
    "tspan",
    "use",
    "view",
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

/// Options API keys whose object value holds component members
const MEMBER_GROUP_OPTIONS: &[&str] = &["methods", "computed", "watch"];

/// Functions inside an object-form member (`{ handler() {}, deep: true }`,
/// `{ get() {}, set(value) {} }`)
const NESTED_MEMBER_NAMES: &[&str] = &["handler", "get", "set"];

/// A member of an Options API component (`methods`, `computed`, `watch`
/// entries and option-level functions such as `data()` or `mounted()`),
/// in script-block coordinates
struct OptionsMember {
    name: String,
    range: Range,
    signature: String,
    doc_comment: Option<String>,
}

/// A call found outside the TypeScript parser's attribution, in file
/// coordinates: its callee (or channel) and the symbol that makes it, when
/// that is not the component (an Options API member, a listener)
struct PendingCall {
    callee: String,
    range: Range,
    owner: Option<(String, Range)>,
}

impl PendingCall {
    fn into_method_call(self, component: &str, component_range: Range) -> MethodCall {
        let (caller, caller_range) = self
            .owner
            .unwrap_or_else(|| (component.to_string(), component_range));
        call_from(&caller, caller_range, &self.callee, self.range)
    }
}

/// A parent's listener for a child component's event: `@save` on
/// `<user-card>`, or `v-model` (the `update:modelValue`/`input` events)
struct TemplateListener {
    channels: Vec<String>,
    range: Range,
    signature: String,
}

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

    /// Members of the Options API component a script block default-exports
    /// (`export default { ... }` or `export default defineComponent({ ... })`)
    fn options_members(&mut self, script: &str) -> Vec<OptionsMember> {
        let Some(tree) = self.script_tree_parser.parse(script, None) else {
            return Vec::new();
        };
        let Some(options) = component_options(tree.root_node()) else {
            return Vec::new();
        };
        member_nodes(options, script)
            .into_iter()
            .filter_map(|member| {
                Some(OptionsMember {
                    name: member_name(member, script)?,
                    range: node_range(member),
                    signature: member_signature(member, script),
                    doc_comment: self.script_parser.extract_doc_comment(&member, script),
                })
            })
            .collect()
    }

    /// Symbols for a block's Options API members, in file coordinates.
    /// Members the TypeScript parser already reported are skipped.
    /// Members the TypeScript parser already reported (as object methods)
    /// become the component's; the rest are added.
    fn options_member_symbols(
        &mut self,
        block: &ScriptBlock,
        script: &str,
        existing: &mut [Symbol],
        file_id: FileId,
        counter: &mut SymbolCounter,
    ) -> Vec<Symbol> {
        let component = self.component_name();
        let component_scope = ScopeContext::ClassMember {
            class_name: Some(component.as_str().into()),
        };
        let mut symbols = Vec::new();
        for member in self.options_members(script) {
            let range = shift_range(member.range, block.origin);
            let reported = existing
                .iter_mut()
                .find(|s| *s.name == *member.name && s.range.start_line == range.start_line);
            if let Some(symbol) = reported {
                symbol.scope_context = Some(component_scope.clone());
                continue;
            }
            let symbol = Symbol::new(
                counter.next_id(),
                member.name,
                SymbolKind::Method,
                file_id,
                range,
            )
            .with_signature(member.signature)
            .with_visibility(Visibility::Public)
            .with_scope(component_scope.clone());
            let Some(doc) = member.doc_comment else {
                symbols.push(symbol);
                continue;
            };
            symbols.push(symbol.with_doc(doc));
        }
        symbols
    }

    /// Calls in a script block that the TypeScript parser reports without a
    /// caller (top-level code, anonymous callbacks, `name: function () {}`
    /// members), in file coordinates
    fn unattributed_script_calls(&mut self, script: &str, origin: Point) -> Vec<PendingCall> {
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
        let members = self.options_members(script);
        let component = self.component_name();

        let Some(tree) = self.script_tree_parser.parse(script, None) else {
            return Vec::new();
        };
        let root = tree.root_node();
        let channels = channels::scan_script(root, script, Some(&component));
        call_sites(root, script)
            .into_iter()
            .filter(|(_, range)| !attributed.contains(&(range.start_line, range.start_column)))
            .map(|(callee, range)| {
                let channel = channels.as_ref().and_then(|c| c.channel_at(range));
                let endpoint = channels.as_ref().and_then(|c| c.endpoint_at(range));
                let owner = endpoint
                    .map(|endpoint| (endpoint.channel.clone(), endpoint.range))
                    .or_else(|| {
                        innermost_member(&members, range)
                            .map(|member| (member.name.clone(), member.range))
                    });
                PendingCall {
                    callee: channel.unwrap_or(callee).to_string(),
                    range: shift_range(range, origin),
                    owner: owner.map(|(name, range)| (name, shift_range(range, origin))),
                }
            })
            .collect()
    }

    /// Calls made from the template, in file coordinates
    fn template_calls(&mut self, root: Node, code: &str) -> Vec<PendingCall> {
        let component = self.component_name();
        let aliases = self.component_aliases(code);
        let scope = ScanScope {
            owner: Some(&component),
            bare_emit: code.contains("defineEmits"),
        };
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
                        scope,
                    );
                    calls.extend(found);
                }
            }
            if node.kind() == "directive_attribute" {
                calls.extend(self.directive_calls(node, code, scope, &aliases));
            }
            let mut cursor = node.walk();
            stack.extend(node.named_children(&mut cursor));
        }
        calls
    }

    /// Calls in one directive's value; a listener on a child component
    /// makes them
    fn directive_calls(
        &mut self,
        directive: Node,
        code: &str,
        scope: ScanScope,
        aliases: &HashMap<String, String>,
    ) -> Vec<PendingCall> {
        let owner = template_listener(directive, code, aliases)
            .and_then(|listener| Some((listener.channels.into_iter().next()?, listener.range)));
        let mut calls = self.directive_value_calls(directive, code, scope);
        for call in &mut calls {
            call.owner.clone_from(&owner);
        }
        calls
    }

    fn directive_value_calls(
        &mut self,
        directive: Node,
        code: &str,
        scope: ScanScope,
    ) -> Vec<PendingCall> {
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
                scope,
            );
        }

        // `@click="save"` names the handler: a call to `save`
        let trimmed = text.trim();
        if kind == "v-on" && is_member_path(trimmed) {
            return vec![PendingCall {
                callee: trimmed.to_string(),
                range: node_range(value),
                owner: None,
            }];
        }

        if kind == "v-on" {
            return self.expression_calls(text, origin, ExpressionForm::Statements, scope);
        }

        self.expression_calls(text, origin, ExpressionForm::Expression, scope)
    }

    /// Calls in a template expression starting at `origin` in the file;
    /// `$emit('save')` becomes a send on the component's `save` channel
    fn expression_calls(
        &mut self,
        text: &str,
        origin: Point,
        form: ExpressionForm,
        scope: ScanScope,
    ) -> Vec<PendingCall> {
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
        let root = tree.root_node();
        let channels = channels::scan(root, source, scope);
        call_sites(root, source)
            .into_iter()
            .map(|(callee, range)| {
                let channel = channels.as_ref().and_then(|c| c.channel_at(range));
                PendingCall {
                    callee: channel.unwrap_or(callee).to_string(),
                    range: shift_range(range, origin),
                    owner: None,
                }
            })
            .collect()
    }

    /// Components the scripts import under another name: `import
    /// ForumThreadTimeline from './thread-timeline'` maps
    /// `ForumThreadTimeline` to the file's own component, `ThreadTimeline`,
    /// which is what that component's events are named after
    fn component_aliases(&mut self, code: &str) -> HashMap<String, String> {
        let Some(file_id) = FileId::new(1) else {
            return HashMap::new();
        };
        self.find_imports(code, file_id)
            .into_iter()
            .filter(|import| import.name.is_none())
            .filter_map(|import| {
                let local = import.alias?;
                let component = component_name_from_path(Path::new(&import.path))?;
                (component != local).then_some((local, component))
            })
            .collect()
    }

    /// Callable symbols this file defines, in file coordinates
    fn callable_symbols(&mut self, code: &str) -> Vec<(String, Range)> {
        let Some(file_id) = FileId::new(1) else {
            return Vec::new();
        };
        let mut counter = SymbolCounter::new();
        LanguageParser::parse(self, code, file_id, &mut counter)
            .into_iter()
            .filter(|s| {
                matches!(
                    s.kind,
                    SymbolKind::Function | SymbolKind::Method | SymbolKind::Module
                )
            })
            .map(|s| (s.name.to_string(), s.range))
            .collect()
    }

    /// Credit each call to a symbol of this file: calls whose reported
    /// caller is not one (a local arrow function inside a method, a quoted
    /// watcher key) go to the innermost symbol around them, and the plain
    /// calls find_calls dropped for that reason come back the same way
    fn credit_known_callers(&mut self, code: &str, calls: Vec<MethodCall>) -> Vec<MethodCall> {
        let symbols = self.callable_symbols(code);
        let is_symbol = |caller: &str| symbols.iter().any(|(name, _)| name == caller);
        let plain: Vec<MethodCall> = self
            .find_in_scripts(code, |parser, script| parser.find_calls(script))
            .into_iter()
            .filter(|(caller, _, _)| !is_symbol(caller))
            .map(|(caller, callee, range)| call_from(caller, range, callee, range))
            .collect();

        let mut seen = HashSet::new();
        let mut credited = Vec::new();
        for mut call in calls.into_iter().chain(plain) {
            if !is_symbol(&call.caller) {
                let Some((name, range)) = innermost_symbol(&symbols, call.range) else {
                    continue;
                };
                call.caller = name.clone();
                call.caller_range = Some(*range);
            }
            let key = (
                call.caller.clone(),
                call.method_name.clone(),
                call.range.start_line,
                call.range.start_column,
            );
            if seen.insert(key) {
                credited.push(call);
            }
        }
        credited
    }

    /// Symbols for the template's child-component listeners
    fn template_listener_symbols(
        &mut self,
        root: Node,
        code: &str,
        file_id: FileId,
        counter: &mut SymbolCounter,
    ) -> Vec<Symbol> {
        let component = self.component_name();
        let aliases = self.component_aliases(code);
        let mut symbols = Vec::new();
        let mut stack = template_elements(root);
        while let Some(node) = stack.pop() {
            let mut cursor = node.walk();
            stack.extend(node.named_children(&mut cursor));
            if node.kind() != "directive_attribute" {
                continue;
            }
            let Some(listener) = template_listener(node, code, &aliases) else {
                continue;
            };
            for channel in listener.channels {
                let symbol = Symbol::new(
                    counter.next_id(),
                    channel,
                    SymbolKind::Method,
                    file_id,
                    listener.range,
                )
                .with_signature(listener.signature.as_str())
                .with_visibility(Visibility::Public)
                .with_scope(ScopeContext::ClassMember {
                    class_name: Some(component.as_str().into()),
                });
                symbols.push(symbol);
            }
        }
        symbols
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
        symbols.extend(self.template_listener_symbols(root, code, file_id, symbol_counter));
        for block in script_blocks(root, code) {
            let script = &code[block.start_byte..block.end_byte];
            // The trait's parse adds channel endpoints (listeners) to the symbols
            let script_symbols =
                LanguageParser::parse(&mut self.script_parser, script, file_id, symbol_counter);
            symbols.extend(script_symbols.into_iter().map(|mut symbol| {
                symbol.range = shift_range(symbol.range, block.origin);
                symbol
            }));
            let members =
                self.options_member_symbols(&block, script, &mut symbols, file_id, symbol_counter);
            symbols.extend(members);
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
        let calls = self.find_in_scripts(code, |parser, script| parser.find_calls(script));
        // Calls made from something that is not a symbol (a local arrow
        // function, a quoted watcher key) come back from find_method_calls,
        // credited to the symbol around them
        let symbols = self.callable_symbols(code);
        calls
            .into_iter()
            .filter(|(caller, _, _)| symbols.iter().any(|(name, _)| name == caller))
            .collect()
    }

    fn find_method_calls(&mut self, code: &str) -> Vec<MethodCall> {
        let Some(tree) = self.parse_sfc(code) else {
            return Vec::new();
        };
        let root = tree.root_node();

        let component = self.component_name();
        let component_range = node_range(root);
        let mut calls = Vec::new();
        for block in script_blocks(root, code) {
            let script = &code[block.start_byte..block.end_byte];
            for mut call in self.script_parser.find_method_calls(script) {
                call.range = shift_range(call.range, block.origin);
                call.caller_range = call.caller_range.map(|r| shift_range(r, block.origin));
                calls.push(call);
            }
            let pending = self.unattributed_script_calls(script, block.origin);
            calls.extend(
                pending
                    .into_iter()
                    .map(|call| call.into_method_call(&component, component_range)),
            );
        }
        let template_calls = self.template_calls(root, code);
        calls.extend(
            template_calls
                .into_iter()
                .map(|call| call.into_method_call(&component, component_range)),
        );
        self.credit_known_callers(code, calls)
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
        self.script_parser
            .set_channel_owner(Some(self.component_name()));
    }

    fn find_owned_relationships(&mut self, code: &str) -> Vec<OwnedRelationship> {
        let Some(tree) = self.parse_sfc(code) else {
            return Vec::new();
        };
        let root = tree.root_node();
        let component = self.component_name();
        let from_range = node_range(root);
        let relationship =
            |to_name: String, to_range: Range, kind: RelationKind| OwnedRelationship {
                from_name: component.clone(),
                from_range,
                to_name,
                to_range,
                kind,
            };

        let mut relationships: Vec<OwnedRelationship> = template_components(root, code)
            .into_iter()
            .map(|(name, range)| relationship(name, range, RelationKind::Uses))
            .collect();

        for block in script_blocks(root, code) {
            let script = &code[block.start_byte..block.end_byte];
            let defines = self.options_members(script).into_iter().map(|member| {
                let range = shift_range(member.range, block.origin);
                relationship(member.name, range, RelationKind::Defines)
            });
            relationships.extend(defines);
        }
        relationships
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

/// Component a template tag refers to, if it is not a native element or a
/// Vue built-in: `<UserCard>`, `<user-card>` and `<usercard>` give
/// `UserCard`, `UserCard` and `Usercard`. As in Vue, a lowercase tag that is
/// not a native element can name a registered component (`<lightbox>`).
pub(crate) fn component_for_tag(tag: &str) -> Option<String> {
    if NATIVE_TAGS.contains(&tag) {
        return None;
    }
    let is_pascal = tag.chars().next().is_some_and(char::is_uppercase);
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

/// The child-component listener a directive declares, if any: `@save` and
/// `v-on:save` (not `.native`, which listens to the DOM), `v-model` and
/// `.sync` bindings
fn template_listener(
    directive: Node,
    code: &str,
    aliases: &HashMap<String, String>,
) -> Option<TemplateListener> {
    let start_tag = directive.parent()?;
    let tag = first_child_of_kind(start_tag, "tag_name")?;
    let child = component_for_tag(&code[tag.byte_range()])?;
    let child = aliases.get(&child).cloned().unwrap_or(child);
    let argument = directive_argument(directive, code);
    let events = match (directive_kind(directive, code), argument) {
        ("v-model", None) => vec!["update:modelValue".to_string(), "input".to_string()],
        ("v-model", Some(argument)) => vec![format!("update:{argument}")],
        ("v-on", Some(_)) if has_modifier(directive, code, "native") => return None,
        ("v-on", Some(argument)) => vec![argument.to_string()],
        // Vue 2's `:title.sync` listens for `update:title`
        ("v-bind", Some(argument)) if has_modifier(directive, code, "sync") => {
            vec![format!("update:{argument}")]
        }
        _ => return None,
    };
    let directive_text = code[directive.byte_range()]
        .lines()
        .next()
        .unwrap_or_default();
    Some(TemplateListener {
        channels: events
            .iter()
            .map(|event| component_channel(&child, event))
            .collect(),
        range: node_range(directive),
        signature: format!("<{} {directive_text}>", &code[tag.byte_range()]),
    })
}

/// A directive's static argument: `update:showing` in `@update:showing.x`
fn directive_argument<'a>(directive: Node, code: &'a str) -> Option<&'a str> {
    let mut cursor = directive.walk();
    let values: Vec<Node> = directive
        .children(&mut cursor)
        .filter(|child| child.kind() == "directive_value")
        .collect();
    let first = values.first()?;
    let last = values.last()?;
    Some(&code[first.start_byte()..last.end_byte()])
}

fn has_modifier(directive: Node, code: &str, name: &str) -> bool {
    let Some(modifiers) = first_child_of_kind(directive, "directive_modifiers") else {
        return false;
    };
    let mut cursor = modifiers.walk();
    modifiers
        .named_children(&mut cursor)
        .any(|modifier| &code[modifier.byte_range()] == name)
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

/// The options object a script default-exports: `export default { ... }`,
/// or the first argument of `export default defineComponent({ ... })`
fn component_options(root: Node) -> Option<Node> {
    let mut cursor = root.walk();
    let exports: Vec<Node> = root
        .named_children(&mut cursor)
        .filter(|child| child.kind() == "export_statement")
        .collect();
    exports.into_iter().find_map(|export| {
        let mut cursor = export.walk();
        let is_default = export.children(&mut cursor).any(|c| c.kind() == "default");
        if !is_default {
            return None;
        }
        options_object(export.child_by_field_name("value")?)
    })
}

fn options_object(value: Node) -> Option<Node> {
    if value.kind() == "object" {
        return Some(value);
    }
    if value.kind() != "call_expression" {
        return None;
    }
    let arguments = value.child_by_field_name("arguments")?;
    let mut cursor = arguments.walk();
    let first = arguments.named_children(&mut cursor).next();
    first.filter(|argument| argument.kind() == "object")
}

/// Member-defining nodes of an options object: option-level functions
/// (`data()`, `mounted()`, `setup()`) and the entries of `methods`,
/// `computed` and `watch`
fn member_nodes<'tree>(options: Node<'tree>, script: &str) -> Vec<Node<'tree>> {
    let mut members = Vec::new();
    let mut cursor = options.walk();
    let entries: Vec<Node> = options.named_children(&mut cursor).collect();
    for entry in entries {
        if entry.kind() == "method_definition" {
            members.push(entry);
            continue;
        }
        if entry.kind() != "pair" {
            continue;
        }
        let is_group = member_name(entry, script)
            .is_some_and(|name| MEMBER_GROUP_OPTIONS.contains(&name.as_str()));
        let Some(group) = entry.child_by_field_name("value") else {
            continue;
        };
        if !is_group || group.kind() != "object" {
            continue;
        }
        let mut group_cursor = group.walk();
        let group_members: Vec<Node> = group
            .named_children(&mut group_cursor)
            .filter(|member| matches!(member.kind(), "method_definition" | "pair"))
            .collect();
        for member in group_members {
            members.push(member);
            members.extend(nested_members(member, script));
        }
    }
    members
}

/// `handler`, `get` and `set` functions of an object-form member
fn nested_members<'tree>(member: Node<'tree>, script: &str) -> Vec<Node<'tree>> {
    let Some(value) = member.child_by_field_name("value") else {
        return Vec::new();
    };
    if value.kind() != "object" {
        return Vec::new();
    }
    let mut cursor = value.walk();
    value
        .named_children(&mut cursor)
        .filter(|entry| matches!(entry.kind(), "method_definition" | "pair"))
        .filter(|entry| {
            member_name(*entry, script)
                .is_some_and(|name| NESTED_MEMBER_NAMES.contains(&name.as_str()))
        })
        .collect()
}

/// Name of a method or property: `save() {}`, `save: () => {}` and
/// `'user.name'(value) {}` give `save`, `save` and `user.name`
fn member_name(member: Node, script: &str) -> Option<String> {
    let key = member
        .child_by_field_name("name")
        .or_else(|| member.child_by_field_name("key"))?;
    let name = script[key.byte_range()].trim_matches(|c| c == '\'' || c == '"' || c == '`');
    if name.is_empty() {
        return None;
    }
    Some(name.to_string())
}

/// A member's declaration without its body: `save(event)`,
/// `total: function ()`, `fullName: {`
fn member_signature(member: Node, script: &str) -> String {
    let body = member.child_by_field_name("body").or_else(|| {
        member
            .child_by_field_name("value")
            .and_then(|value| value.child_by_field_name("body"))
    });
    let end = body.map_or(member.end_byte(), |body| body.start_byte());
    let text = &script[member.start_byte()..end];
    let first_line = text.lines().next().unwrap_or_default();
    first_line.trim().trim_end_matches("=>").trim().to_string()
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

/// The innermost symbol whose range holds `range`'s start
fn innermost_symbol(symbols: &[(String, Range)], range: Range) -> Option<&(String, Range)> {
    let start = (range.start_line, range.start_column);
    symbols
        .iter()
        .filter(|(_, symbol)| {
            let symbol_start = (symbol.start_line, symbol.start_column);
            let symbol_end = (symbol.end_line, symbol.end_column);
            symbol_start <= start && start < symbol_end
        })
        .min_by_key(|(_, symbol)| (symbol.end_line - symbol.start_line, symbol.end_column))
}

/// The innermost member whose range holds `range`'s start
fn innermost_member(members: &[OptionsMember], range: Range) -> Option<&OptionsMember> {
    let start = (range.start_line, range.start_column);
    members
        .iter()
        .filter(|member| {
            let member_start = (member.range.start_line, member.range.start_column);
            let member_end = (member.range.end_line, member.range.end_column);
            member_start <= start && start < member_end
        })
        .min_by_key(|member| {
            (
                member.range.end_line - member.range.start_line,
                member.range.end_column,
            )
        })
}

/// A call made by `caller`: `a.b.save` calls `save` on `a.b`
fn call_from(caller: &str, caller_range: Range, callee: &str, range: Range) -> MethodCall {
    if channels::is_channel_name(callee) {
        return MethodCall::new(caller, callee, range).with_caller_range(caller_range);
    }
    let Some((receiver, method)) = callee.rsplit_once('.') else {
        return MethodCall::new(caller, callee, range).with_caller_range(caller_range);
    };
    let call = MethodCall::new(caller, method, range)
        .with_receiver(receiver)
        .with_caller_range(caller_range);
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
        assert_eq!(component_for_tag("lightbox"), Some("Lightbox".to_string()));
        assert_eq!(component_for_tag("div"), None);
        assert_eq!(component_for_tag("header"), None);
        assert_eq!(component_for_tag("linearGradient"), None);
        assert_eq!(component_for_tag("slot"), None);
        assert_eq!(component_for_tag("template"), None);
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

        // A handler on a child component is called by the parent's listener
        assert!(
            calls
                .iter()
                .any(|c| c.caller == "UserCard@select" && c.method_name == "handleSelect")
        );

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
    fn options_api_members_are_component_methods() {
        let code = r#"<template>
    <button @click="save">{{ label }}</button>
</template>
<script>
export default defineComponent({
    data() {
        return { saving: false };
    },
    computed: {
        label() { return this.saving ? 'Saving' : 'Save'; },
        fullName: { get() { return ''; }, set(value) {} },
    },
    watch: {
        'form.name'(value) { this.validate(value); },
        items: {
            handler: function () { this.load(); },
            deep: true,
        },
    },
    mounted() {
        this.load();
    },
    methods: {
        /** Saves the form */
        save() {
            this.validate();
        },
        validate: function (value) {},
        load: async () => {},
    },
});
</script>
"#;
        let mut parser = parser_for("src/SaveButton.vue");
        let mut counter = SymbolCounter::new();
        let symbols = parser.parse(code, FileId::new(1).unwrap(), &mut counter);

        let methods: Vec<&str> = symbols
            .iter()
            .filter(|s| s.kind == SymbolKind::Method)
            .map(|s| &*s.name)
            .collect();
        for expected in [
            "data",
            "label",
            "fullName",
            "form.name",
            "mounted",
            "save",
            "validate",
            "load",
        ] {
            assert!(
                methods.contains(&expected),
                "missing {expected} in {methods:?}"
            );
        }
        assert!(!methods.contains(&"methods") && !methods.contains(&"computed"));

        let save = symbols.iter().find(|s| &*s.name == "save").unwrap();
        assert_eq!(save.range.start_line, line_of(code, "save() {"));
        assert_eq!(save.signature.as_deref(), Some("save()"));
        assert_eq!(save.doc_comment.as_deref(), Some("Saves the form"));
        assert_eq!(
            save.scope_context,
            Some(ScopeContext::ClassMember {
                class_name: Some("SaveButton".into())
            })
        );

        // The component defines its members
        let defines: Vec<String> = parser
            .find_owned_relationships(code)
            .into_iter()
            .filter(|r| r.kind == RelationKind::Defines && r.from_name == "SaveButton")
            .map(|r| r.to_name)
            .collect();
        assert!(defines.contains(&"save".to_string()));
        assert!(defines.contains(&"mounted".to_string()));

        // Calls inside members belong to the member; template handlers to the component
        let calls = parser.find_method_calls(code);
        assert!(calls.iter().any(|c| c.caller == "save"
            && c.method_name == "validate"
            && c.receiver.as_deref() == Some("this")));
        assert!(
            calls
                .iter()
                .any(|c| c.caller == "SaveButton" && c.method_name == "save")
        );

        // A call in a `name: function () {}` member belongs to the innermost member
        let load_line = line_of(code, "handler: function () { this.load(); }");
        let load = calls
            .iter()
            .find(|c| c.method_name == "load" && c.range.start_line == load_line)
            .unwrap();
        assert_eq!(load.caller, "handler");
        assert!(methods_named(&symbols, "handler"));
    }

    fn methods_named(symbols: &[Symbol], name: &str) -> bool {
        symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Method && &*s.name == name)
    }

    #[test]
    fn events_become_channels() {
        let code = r#"<template>
    <user-card @save="onSave" v-model="name" @click.native="ignored" :selected-ids.sync="ids" :plain="x"></user-card>
    <button @click="$emit('close-all')">Close</button>
</template>
<script>
export default {
    mounted() {
        this.$bus.$on('login', function () {
            this.refresh();
        });
    },
    methods: {
        onSave() {},
        refresh() {},
        signOut() {
            this.$bus.$emit('logout');
            this.$emit('signed-out');
        },
    },
};
</script>
"#;
        let mut parser = parser_for("src/AccountPanel.vue");
        let mut counter = SymbolCounter::new();
        let symbols = parser.parse(code, FileId::new(1).unwrap(), &mut counter);

        for listener in [
            "$bus/login",
            "UserCard@save",
            "UserCard@update:modelValue",
            "UserCard@input",
            "UserCard@update:selectedIds",
        ] {
            let symbol = symbols.iter().find(|s| &*s.name == listener);
            let symbol = symbol.unwrap_or_else(|| panic!("missing {listener}"));
            assert_eq!(symbol.kind, SymbolKind::Method);
            assert_eq!(
                symbol.scope_context,
                Some(ScopeContext::ClassMember {
                    class_name: Some("AccountPanel".into())
                })
            );
        }
        assert!(
            !symbols
                .iter()
                .any(|s| s.name.contains("click") || s.name.contains("plain"))
        );
        let login = symbols.iter().find(|s| &*s.name == "$bus/login").unwrap();
        assert_eq!(login.range.start_line, line_of(code, "$on('login'"));

        let calls = parser.find_method_calls(code);
        let has = |caller: &str, method: &str| {
            calls
                .iter()
                .any(|c| c.caller == caller && c.method_name == method)
        };
        // Calls inside a listener belong to it
        assert!(has("$bus/login", "refresh"), "{calls:#?}");
        assert!(!has("mounted", "refresh"));
        // Sends name their channel
        assert!(has("signOut", "$bus/logout"));
        assert!(has("signOut", "AccountPanel@signedOut"));
        assert!(has("AccountPanel", "AccountPanel@closeAll"));
        // The parent's listener calls the handler
        assert!(has("UserCard@save", "onSave"));
        assert!(!has("AccountPanel", "onSave"));

        // The rewritten calls are not reported again as plain calls
        let plain = parser.find_calls(code);
        assert!(
            !plain
                .iter()
                .any(|(caller, callee, _)| *caller == "mounted" && callee.contains("refresh"))
        );
    }

    #[test]
    fn calls_from_unindexed_functions_go_to_the_enclosing_symbol() {
        let code = r#"<template>
    <forum-timeline @input="onInput"></forum-timeline>
</template>
<script>
import ForumTimeline from './reusable/thread-timeline';

export default {
    components: { ForumTimeline },
    created() {
        const loadUser = async () => {
            await this.$store.dispatch('ensureUser');
            track();
        };
        loadUser();
    },
    watch: {
        '$store.getters.term'(term) {
            this.refresh(term);
        },
    },
};
</script>
"#;
        let mut parser = parser_for("src/ForumThread.vue");
        let calls = parser.find_method_calls(code);
        let has = |caller: &str, method: &str| {
            calls
                .iter()
                .any(|c| c.caller == caller && c.method_name == method)
        };
        assert!(has("created", "actions/ensureUser"), "{calls:#?}");
        assert!(has("created", "track"));
        assert!(has("$store.getters.term", "refresh"));
        assert!(!calls.iter().any(|c| c.caller == "loadUser"));
        assert!(
            !parser
                .find_calls(code)
                .iter()
                .any(|(caller, _, _)| *caller == "loadUser")
        );

        // The listener is named after the imported file's component
        let mut counter = SymbolCounter::new();
        let symbols = parser.parse(code, FileId::new(1).unwrap(), &mut counter);
        assert!(symbols.iter().any(|s| &*s.name == "ThreadTimeline@input"));
        assert!(has("ThreadTimeline@input", "onInput"));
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
