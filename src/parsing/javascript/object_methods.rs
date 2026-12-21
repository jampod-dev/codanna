//! Functions defined inside object literals.
//!
//! Much JavaScript defines its functions as object members rather than as
//! declarations: service modules (`export default { login() {} }`), helper
//! objects (`const api = { load: async () => {} }`), framework options
//! (`new Vue({ sockets: { connect() {} } })`) and store sections
//! (`actions: { populate() {} }`). This finds those members so the
//! JavaScript and TypeScript parsers can index them as methods, and hands
//! each call inside one to it instead of to the enclosing declaration.
//!
//! An object counts when it defines something: it is bound to a variable,
//! assigned (`module.exports = {}`), exported, or written at module level
//! (`new Vue({...})`). Objects nested in one count too and share its owner,
//! as Vue options do (`methods`, `computed` and `sockets` all live on
//! `this`). Objects passed inside a function body (`$.ajax({ success() {} })`)
//! are callbacks: their calls stay with the enclosing function.

use crate::parsing::method_call::MethodCall;
use crate::symbol::ScopeContext;
use crate::types::SymbolCounter;
use crate::{FileId, Range, Symbol, SymbolKind, Visibility};
use std::collections::HashSet;
use tree_sitter::Node;

/// Owner of a default-exported object's members
pub(crate) const DEFAULT_EXPORT_OWNER: &str = "default";

const FUNCTION_VALUES: &[&str] = &[
    "function_expression",
    "function",
    "arrow_function",
    "generator_function",
];

const FUNCTION_SCOPES: &[&str] = &[
    "function_declaration",
    "generator_function_declaration",
    "function_expression",
    "function",
    "arrow_function",
    "generator_function",
    "method_definition",
];

/// A function defined as an object member
#[derive(Debug, Clone)]
pub(crate) struct ObjectMethod {
    /// Byte range of the member's name in the source (quotes excluded)
    name_bytes: (usize, usize),
    /// The object it belongs to: its binding (`api`), `default` for a
    /// default export, or the callee it is passed to (`Vue`)
    pub owner: String,
    pub range: Range,
    pub signature: String,
    pub doc_comment: Option<String>,
}

impl ObjectMethod {
    pub(crate) fn name<'a>(&self, code: &'a str) -> &'a str {
        &code[self.name_bytes.0..self.name_bytes.1]
    }
}

/// Object methods in one syntax tree, with the named functions around
/// them, which keep their own calls
#[derive(Default)]
pub(crate) struct ObjectMethods {
    methods: Vec<ObjectMethod>,
    /// Ranges of other named functions: declarations, `const f = () => {}`,
    /// class methods
    named_scopes: Vec<Range>,
}

/// Object methods in a JavaScript or TypeScript syntax tree
pub(crate) fn scan(root: Node, code: &str) -> ObjectMethods {
    let default_binding = default_exported_binding(root, code);
    let mut found = ObjectMethods::default();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));

        if let Some(range) = named_scope(node) {
            found.named_scopes.push(range);
        }
        if node.kind() != "object" {
            continue;
        }
        let Some(owner) = defining_owner(node, code, default_binding.as_deref()) else {
            continue;
        };
        collect_members(node, code, &owner, &mut found.methods);
    }
    found
        .methods
        .sort_by_key(|m| (m.range.start_line, m.range.start_column));
    found
}

/// `api` in `const api = {...}; export default api;`
fn default_exported_binding(root: Node, code: &str) -> Option<String> {
    let mut cursor = root.walk();
    let exports: Vec<Node> = root
        .named_children(&mut cursor)
        .filter(|child| child.kind() == "export_statement")
        .collect();
    exports.into_iter().find_map(|export| {
        let value = export.child_by_field_name("value")?;
        (value.kind() == "identifier").then(|| code[value.byte_range()].to_string())
    })
}

/// Range of a named function that is not an object member
fn named_scope(node: Node) -> Option<Range> {
    match node.kind() {
        "function_declaration" | "generator_function_declaration" => Some(node_range(node)),
        "method_definition" if node.parent()?.kind() == "class_body" => Some(node_range(node)),
        "variable_declarator" => {
            let value = node.child_by_field_name("value")?;
            FUNCTION_VALUES
                .contains(&value.kind())
                .then(|| node_range(value))
        }
        _ => None,
    }
}

/// Owner of an object that defines something, or `None` for a callback
/// argument or a nested object (collected with its parent)
fn defining_owner(object: Node, code: &str, default_binding: Option<&str>) -> Option<String> {
    let parent = object.parent()?;
    match parent.kind() {
        "variable_declarator" => {
            let name = &code[parent.child_by_field_name("name")?.byte_range()];
            if default_binding == Some(name) {
                return Some(DEFAULT_EXPORT_OWNER.to_string());
            }
            Some(name.to_string())
        }
        "export_statement" => Some(DEFAULT_EXPORT_OWNER.to_string()),
        "assignment_expression" => {
            let target = &code[parent.child_by_field_name("left")?.byte_range()];
            if target == "module.exports" {
                return Some(DEFAULT_EXPORT_OWNER.to_string());
            }
            Some(target.trim_end_matches(".prototype").to_string())
        }
        "arguments" => {
            if inside_function(parent) {
                return None;
            }
            let call = parent.parent()?;
            let field = if call.kind() == "new_expression" {
                "constructor"
            } else {
                "function"
            };
            Some(code[call.child_by_field_name(field)?.byte_range()].to_string())
        }
        _ => None,
    }
}

fn inside_function(node: Node) -> bool {
    let mut current = node.parent();
    while let Some(ancestor) = current {
        if FUNCTION_SCOPES.contains(&ancestor.kind()) {
            return true;
        }
        current = ancestor.parent();
    }
    false
}

/// Function members of an object and of the objects nested in it
fn collect_members(object: Node, code: &str, owner: &str, out: &mut Vec<ObjectMethod>) {
    let mut cursor = object.walk();
    let entries: Vec<Node> = object.named_children(&mut cursor).collect();
    for entry in entries {
        let value = entry.child_by_field_name("value");
        if let Some(nested) = value.filter(|v| entry.kind() == "pair" && v.kind() == "object") {
            collect_members(nested, code, owner, out);
            continue;
        }
        let body = match entry.kind() {
            "method_definition" => entry.child_by_field_name("body"),
            "pair" => value
                .filter(|v| FUNCTION_VALUES.contains(&v.kind()))
                .and_then(|v| v.child_by_field_name("body")),
            _ => None,
        };
        let Some(body) = body else {
            continue;
        };
        let Some(name_bytes) = member_name(entry) else {
            continue;
        };
        let head = &code[entry.start_byte()..body.start_byte()];
        out.push(ObjectMethod {
            name_bytes,
            owner: owner.to_string(),
            range: node_range(entry),
            signature: head
                .lines()
                .next()
                .unwrap_or_default()
                .trim()
                .trim_end_matches("=>")
                .trim()
                .to_string(),
            doc_comment: doc_comment(entry, code),
        });
    }
}

/// Byte range of a member's plain name: `save` in `save() {}`, `'save'`
/// or `save: () => {}`; computed names have none
fn member_name(entry: Node) -> Option<(usize, usize)> {
    let key = entry
        .child_by_field_name("name")
        .or_else(|| entry.child_by_field_name("key"))?;
    match key.kind() {
        "property_identifier" | "identifier" | "private_property_identifier" => {
            Some((key.start_byte(), key.end_byte()))
        }
        "string" => {
            let mut cursor = key.walk();
            let fragment = key
                .named_children(&mut cursor)
                .find(|child| child.kind() == "string_fragment")?;
            Some((fragment.start_byte(), fragment.end_byte()))
        }
        _ => None,
    }
}

/// A JSDoc comment (`/** ... */`) right before a member
fn doc_comment(entry: Node, code: &str) -> Option<String> {
    let previous = entry.prev_named_sibling()?;
    if previous.kind() != "comment" {
        return None;
    }
    let text = &code[previous.byte_range()];
    if !text.starts_with("/**") {
        return None;
    }
    let cleaned = text
        .trim_start_matches("/**")
        .trim_end_matches("*/")
        .lines()
        .map(|line| line.trim().trim_start_matches('*').trim())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    (!cleaned.is_empty()).then_some(cleaned)
}

impl ObjectMethods {
    pub(crate) fn is_empty(&self) -> bool {
        self.methods.is_empty()
    }

    /// The object method a call at `range` is made from: the innermost
    /// scope around it, when that scope is an object method
    fn owner_of(&self, range: Range) -> Option<&ObjectMethod> {
        let at = (range.start_line, range.start_column);
        let method = self
            .methods
            .iter()
            .filter(|m| contains(m.range, at))
            .min_by_key(|m| span(m.range))?;
        let inner_named = self
            .named_scopes
            .iter()
            .any(|scope| contains(*scope, at) && span(*scope) < span(method.range));
        (!inner_named).then_some(method)
    }

    /// Plain calls credited to the object method they are made from
    pub(crate) fn credit_plain<'a>(
        &self,
        code: &'a str,
        calls: Vec<(&'a str, &'a str, Range)>,
    ) -> Vec<(&'a str, &'a str, Range)> {
        if self.is_empty() {
            return calls;
        }
        calls
            .into_iter()
            .map(|(caller, callee, range)| match self.owner_of(range) {
                Some(method) => (method.name(code), callee, range),
                None => (caller, callee, range),
            })
            .collect()
    }

    /// Method calls credited to the object method they are made from
    pub(crate) fn credit(&self, code: &str, calls: Vec<MethodCall>) -> Vec<MethodCall> {
        if self.is_empty() {
            return calls;
        }
        calls
            .into_iter()
            .map(|mut call| {
                if let Some(method) = self.owner_of(call.range) {
                    call.caller = method.name(code).to_string();
                    call.caller_range = Some(method.range);
                }
                call
            })
            .collect()
    }

    /// Calls inside object methods that the parser did not report at all
    /// (it names the caller of a `name: function () {}` member after the
    /// variable holding the object, and drops the call when there is none,
    /// as in `new Vue({ sockets: { connect: function () {} } })`), as calls
    /// from the method. `reported` holds the start of every reported call.
    pub(crate) fn unreported_calls(
        &self,
        root: Node,
        code: &str,
        reported: &HashSet<(u32, u16)>,
    ) -> Vec<MethodCall> {
        if self.is_empty() {
            return Vec::new();
        }
        let mut calls = Vec::new();
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            let mut cursor = node.walk();
            stack.extend(node.named_children(&mut cursor));
            if node.kind() != "call_expression" {
                continue;
            }
            let range = node_range(node);
            if reported.contains(&(range.start_line, range.start_column)) {
                continue;
            }
            let Some(method) = self.owner_of(range) else {
                continue;
            };
            let Some(callee) = node.child_by_field_name("function") else {
                continue;
            };
            let Some(call) = call_to(&code[callee.byte_range()], method.name(code), range) else {
                continue;
            };
            calls.push(call.with_caller_range(method.range));
        }
        calls
    }

    /// Method symbols for the object methods `existing` does not hold yet
    pub(crate) fn symbols(
        &self,
        code: &str,
        existing: &[Symbol],
        file_id: FileId,
        counter: &mut SymbolCounter,
    ) -> Vec<Symbol> {
        self.methods
            .iter()
            .filter(|method| {
                let name = method.name(code);
                !existing
                    .iter()
                    .any(|s| &*s.name == name && s.range.start_line == method.range.start_line)
            })
            .map(|method| {
                let symbol = Symbol::new(
                    counter.next_id(),
                    method.name(code),
                    SymbolKind::Method,
                    file_id,
                    method.range,
                )
                .with_signature(method.signature.as_str())
                .with_visibility(Visibility::Public)
                .with_scope(ScopeContext::ClassMember {
                    class_name: Some(method.owner.as_str().into()),
                });
                match &method.doc_comment {
                    Some(doc) => symbol.with_doc(doc.as_str()),
                    None => symbol,
                }
            })
            .collect()
    }
}

/// A call to `save` or `a.b.save` (receiver `a.b`); other callees (`f()()`,
/// `a[b]()`) are not followed
fn call_to(callee: &str, caller: &str, range: Range) -> Option<MethodCall> {
    let is_path = !callee.is_empty()
        && callee
            .chars()
            .all(|c| c == '.' || c == '$' || c == '_' || c.is_ascii_alphanumeric());
    if !is_path {
        return None;
    }
    let Some((receiver, method)) = callee.rsplit_once('.') else {
        return Some(MethodCall::new(caller, callee, range));
    };
    let call = MethodCall::new(caller, method, range).with_receiver(receiver);
    if receiver.starts_with(|c: char| c.is_ascii_uppercase()) {
        return Some(call.static_method());
    }
    Some(call)
}

fn contains(range: Range, at: (u32, u16)) -> bool {
    let start = (range.start_line, range.start_column);
    let end = (range.end_line, range.end_column);
    start <= at && at < end
}

fn span(range: Range) -> (u32, u16) {
    (range.end_line - range.start_line, range.end_column)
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

#[cfg(test)]
mod tests {
    use super::*;
    use tree_sitter::Parser;

    fn scan_js(code: &str) -> (Vec<(String, String)>, ObjectMethods) {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_javascript::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(code, None).unwrap();
        let found = scan(tree.root_node(), code);
        let names = found
            .methods
            .iter()
            .map(|m| (m.name(code).to_string(), m.owner.clone()))
            .collect();
        (names, found)
    }

    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    #[test]
    fn defining_objects_are_found() {
        let code = r#"
export default {
    /** Signs in */
    login(credentials) {},
    logout: function () {},
    'refresh-token': async () => {},
    [computed]() {},
    timeout: 30,
};

const api = { load: () => fetch('/x') };
module.exports.helpers = { pad(value) {} };

new Vue({
    sockets: {
        connect() {},
    },
});
"#;
        let (names, found) = scan_js(code);
        assert_eq!(
            names,
            pairs(&[
                ("login", "default"),
                ("logout", "default"),
                ("refresh-token", "default"),
                ("load", "api"),
                ("pad", "module.exports.helpers"),
                ("connect", "Vue"),
            ])
        );
        assert_eq!(found.methods[0].signature, "login(credentials)");
        assert_eq!(found.methods[0].doc_comment.as_deref(), Some("Signs in"));
        assert_eq!(found.methods[1].signature, "logout: function ()");
    }

    #[test]
    fn default_exported_bindings_are_default() {
        let code = "const authService = { login() {} };\nexport default authService;";
        let (names, _) = scan_js(code);
        assert_eq!(names, pairs(&[("login", "default")]));
    }

    #[test]
    fn callback_objects_inside_functions_are_skipped() {
        let code = "function load() {\n    $.ajax({ success() { render(); } });\n}";
        let (names, found) = scan_js(code);
        assert!(names.is_empty());

        let at = Range::new(1, 28, 1, 36);
        let calls = found.credit_plain(code, vec![("load", "render", at)]);
        assert_eq!(calls[0].0, "load");
    }

    #[test]
    fn unreported_calls_come_from_their_method() {
        let code = "new Vue({\n    sockets: {\n        connect: function () {\n            this.$store.dispatch('x');\n            track();\n        },\n    },\n});";
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_javascript::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(code, None).unwrap();
        let found = scan(tree.root_node(), code);
        let reported = HashSet::from([(4, 12)]);
        let calls = found.unreported_calls(tree.root_node(), code, &reported);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].caller, "connect");
        assert_eq!(calls[0].method_name, "dispatch");
        assert_eq!(calls[0].receiver.as_deref(), Some("this.$store"));
    }

    #[test]
    fn calls_go_to_the_innermost_object_method() {
        let code = "export default {\n    login() {\n        track();\n        function inner() { log(); }\n        [1].map(() => count());\n    },\n};";
        let (_, found) = scan_js(code);
        let at = |line: u32, text: &str| {
            let column = code.lines().nth(line as usize).unwrap().find(text).unwrap() as u16;
            Range::new(line, column, line, column + text.len() as u16)
        };
        let calls = vec![
            ("default", "track", at(2, "track()")),
            ("inner", "log", at(3, "log()")),
            ("default", "count", at(4, "count()")),
        ];
        let credited: Vec<&str> = found
            .credit_plain(code, calls)
            .into_iter()
            .map(|(caller, _, _)| caller)
            .collect();
        assert_eq!(credited, ["login", "inner", "login"]);
    }
}
