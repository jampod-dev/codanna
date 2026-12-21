//! Calls that travel by name instead of by reference.
//!
//! Vue code often reaches other code through a string: an event-bus event
//! (`this.$bus.$emit('login')`), a component event (`this.$emit('save')`,
//! heard by the parent's `@save`) or a Vuex action or mutation
//! (`this.$store.dispatch('populate')`). Both ends of such a call become a
//! *channel*, named after what the code types:
//!
//! | Code                                   | Channel              |
//! |----------------------------------------|----------------------|
//! | `this.$bus.$emit('login')` / `$on`     | `$bus/login`         |
//! | `this.$emit('save')` in `UserCard.vue` | `UserCard@save`      |
//! | `dispatch('populate')` / `actions`     | `actions/populate`   |
//! | `commit('POPULATE')` / `mutations`     | `mutations/POPULATE` |
//!
//! Store channels read like Vuex's own namespaced paths (`cart/add`).
//!
//! Listeners and store members are endpoint symbols named after their
//! channel, and calls inside them belong to them. Senders call the channel,
//! and the resolver links a channel call to every endpoint with that name
//! (see [`is_channel_name`]), since an event can have many listeners.
//!
//! The scan runs on JavaScript and TypeScript syntax trees, in `.js`/`.ts`
//! files and in Vue `<script>` blocks. Component events need the component's
//! name, so they are found only when the caller passes an owner.

use crate::parsing::method_call::MethodCall;
use crate::symbol::ScopeContext;
use crate::types::SymbolCounter;
use crate::{FileId, Range, Symbol, SymbolKind, Visibility};
use std::collections::HashSet;
use tree_sitter::Node;

/// Receivers that are the component itself: `this.$emit`, `vm.$on`
const SELF_RECEIVERS: &[&str] = &["this", "self", "vm", "_this", "that", "_self"];

/// Instance properties that lead to other components, never to a bus
const COMPONENT_LINKS: &[&str] = &["$parent", "$children", "$refs", "$el"];

/// Receivers of the setup context's `emit`: `context.emit('save')`
const SETUP_CONTEXTS: &[&str] = &["context", "ctx", "setupContext"];

/// Vuex calls and the store section each one reaches
const VUEX_SENDS: &[(&str, &str)] = &[("dispatch", "actions"), ("commit", "mutations")];

/// Store sections whose functions become endpoints
const STORE_SECTIONS: &[&str] = &["actions", "mutations"];

/// Text a file must contain for a scan to find anything
const NEEDLES: &[&str] = &[
    "$emit",
    "$on",
    "$once",
    "emit(",
    "dispatch(",
    "commit(",
    "Store(",
    "actions",
    "mutations",
];

const FUNCTION_KINDS: &[&str] = &[
    "function_expression",
    "function",
    "arrow_function",
    "generator_function",
];

/// Whether a call target names a channel rather than a symbol:
/// `$bus/login`, `UserCard@save`, `actions/populate`. JavaScript
/// identifiers contain neither `/` nor `@`.
pub(crate) fn is_channel_name(name: &str) -> bool {
    let Some(split) = name.find(['/', '@']) else {
        return false;
    };
    let (head, rest) = name.split_at(split);
    if head.is_empty() || rest.len() < 2 {
        return false;
    }
    let is_identifier = head
        .chars()
        .all(|c| c == '$' || c == '_' || c.is_ascii_alphanumeric());
    if !is_identifier {
        return false;
    }
    if rest.starts_with('@') {
        return head.starts_with(|c: char| c.is_ascii_uppercase());
    }
    true
}

/// Channel of a component event: `UserCard@save`. Event names are
/// camelized on both ends, as Vue 3 does (`my-event` matches `myEvent`).
pub(crate) fn component_channel(component: &str, event: &str) -> String {
    format!("{component}@{}", camelize(event))
}

fn camelize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut upper = false;
    for c in text.chars() {
        if c == '-' {
            upper = true;
            continue;
        }
        if upper {
            out.extend(c.to_uppercase());
            upper = false;
            continue;
        }
        out.push(c);
    }
    out
}

/// Where a scan runs
#[derive(Clone, Copy, Default)]
pub(crate) struct ScanScope<'a> {
    /// The component the code belongs to, for component events
    pub owner: Option<&'a str>,
    /// Whether a bare `emit('save')` is the component's (`defineEmits`,
    /// or `emit` destructured from the setup context)
    pub bare_emit: bool,
}

impl<'a> ScanScope<'a> {
    /// Scope for a script's own text
    pub(crate) fn for_script(owner: Option<&'a str>, code: &str) -> Self {
        let bare_emit = owner.is_some()
            && ["defineEmits", "{ emit }", "{ emit,", ", emit }", ", emit,"]
                .iter()
                .any(|needle| code.contains(needle));
        Self { owner, bare_emit }
    }
}

/// A call that sends on a channel
struct Send {
    at: (u32, u16),
    channel: String,
}

/// A named entry point: a listener, or a Vuex action or mutation
#[derive(Debug, Clone)]
pub(crate) struct Endpoint {
    pub channel: String,
    /// What the symbol spans; calls inside belong to the endpoint
    pub range: Range,
    pub signature: String,
    /// The handler a listener passes on to: `this.onLogin` in
    /// `$bus.$on('login', this.onLogin)`
    pub delegate: Option<String>,
    pub kind: SymbolKind,
}

/// Channel sends and endpoints found in one syntax tree
#[derive(Default)]
pub(crate) struct Channels {
    sends: Vec<Send>,
    endpoints: Vec<Endpoint>,
    owner: Option<String>,
}

/// Parse `code` and scan it, if it could hold channels
#[cfg(test)]
pub(crate) fn scan_source(
    parser: &mut tree_sitter::Parser,
    code: &str,
    owner: Option<&str>,
) -> Option<Channels> {
    if !could_hold_channels(code) {
        return None;
    }
    let tree = parser.parse(code, None)?;
    scan(tree.root_node(), code, ScanScope::for_script(owner, code))
}

/// Scan a script's parsed tree, if its text could hold channels
pub(crate) fn scan_script(root: Node, code: &str, owner: Option<&str>) -> Option<Channels> {
    if !could_hold_channels(code) {
        return None;
    }
    scan(root, code, ScanScope::for_script(owner, code))
}

fn could_hold_channels(code: &str) -> bool {
    NEEDLES.iter().any(|needle| code.contains(needle))
}

/// Channels in a syntax tree; `None` when there are none
pub(crate) fn scan(root: Node, code: &str, scope: ScanScope) -> Option<Channels> {
    let mut channels = Channels {
        owner: scope.owner.map(str::to_string),
        ..Channels::default()
    };
    channels.endpoints = store_endpoints(root, code);

    let mut bare_vuex = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
        if node.kind() != "call_expression" {
            continue;
        }
        let Some(call) = classify_call(node, code, scope) else {
            continue;
        };
        match call {
            CallRole::Send(channel) => channels.sends.push(Send {
                at: start_of(node),
                channel,
            }),
            CallRole::BareVuexSend(channel) => bare_vuex.push(Send {
                at: start_of(node),
                channel,
            }),
            CallRole::Listener(endpoint) => channels.endpoints.push(endpoint),
        }
    }

    // A bare `commit('X')` is Vuex's only inside a store function, where
    // `commit` comes from the action's context
    let in_store = |send: &Send| {
        channels
            .endpoints
            .iter()
            .any(|e| e.kind == SymbolKind::Function && contains(e.range, send.at))
    };
    let store_sends: Vec<Send> = bare_vuex.into_iter().filter(|s| in_store(s)).collect();
    channels.sends.extend(store_sends);

    if channels.sends.is_empty() && channels.endpoints.is_empty() {
        return None;
    }
    channels.sends.sort_by_key(|send| send.at);
    channels
        .endpoints
        .sort_by_key(|endpoint| (endpoint.range.start_line, endpoint.range.start_column));
    Some(channels)
}

enum CallRole {
    Send(String),
    BareVuexSend(String),
    Listener(Endpoint),
}

fn classify_call(call: Node, code: &str, scope: ScanScope) -> Option<CallRole> {
    let function = call.child_by_field_name("function")?;
    let arguments = call.child_by_field_name("arguments")?;
    let mut cursor = arguments.walk();
    let args: Vec<Node> = arguments
        .named_children(&mut cursor)
        .filter(|arg| arg.kind() != "comment")
        .collect();
    let name = string_value(*args.first()?, code)?;

    if function.kind() == "identifier" {
        return classify_bare_call(&code[function.byte_range()], &name, scope);
    }
    if function.kind() != "member_expression" {
        return None;
    }
    let property = &code[function.child_by_field_name("property")?.byte_range()];
    let receiver = code[function.child_by_field_name("object")?.byte_range()].replace("?.", ".");

    if let Some((_, prefix)) = VUEX_SENDS.iter().find(|(method, _)| *method == property) {
        return is_store_receiver(&receiver).then(|| CallRole::Send(format!("{prefix}/{name}")));
    }
    if property == "emit" && SETUP_CONTEXTS.contains(&receiver.as_str()) {
        return Some(CallRole::Send(component_channel(scope.owner?, &name)));
    }
    let channel = event_channel(&receiver, &name, scope)?;
    if property == "$emit" {
        return Some(CallRole::Send(channel));
    }
    if property != "$on" && property != "$once" {
        return None;
    }
    listener(call, args.get(1).copied()?, code, channel).map(CallRole::Listener)
}

fn classify_bare_call(callee: &str, name: &str, scope: ScanScope) -> Option<CallRole> {
    if let Some((_, prefix)) = VUEX_SENDS.iter().find(|(method, _)| *method == callee) {
        return Some(CallRole::BareVuexSend(format!("{prefix}/{name}")));
    }
    let is_emit = callee == "$emit" || (callee == "emit" && scope.bare_emit);
    if !is_emit {
        return None;
    }
    Some(CallRole::Send(component_channel(scope.owner?, name)))
}

/// `this.$store`, `store`, `context`: receivers of Vuex's `dispatch`/`commit`
fn is_store_receiver(receiver: &str) -> bool {
    let last = receiver.rsplit('.').next().unwrap_or(receiver);
    last.to_ascii_lowercase().ends_with("store") || SETUP_CONTEXTS.contains(&last)
}

/// The channel an `$emit`/`$on` receiver talks on: the component's own
/// events for `this`, a bus named after the receiver's last segment
/// otherwise (`this.$bus`, `this.$root.$bus` and `$bus` are one bus)
fn event_channel(receiver: &str, event: &str, scope: ScanScope) -> Option<String> {
    if SELF_RECEIVERS.contains(&receiver) {
        return Some(component_channel(scope.owner?, event));
    }
    let is_path = receiver
        .chars()
        .all(|c| c == '.' || c == '$' || c == '_' || c.is_ascii_alphanumeric());
    if !is_path {
        return None;
    }
    let segments: Vec<&str> = receiver.split('.').collect();
    if segments
        .iter()
        .any(|segment| COMPONENT_LINKS.contains(segment))
    {
        return None;
    }
    let bus = segments.last()?;
    if bus.is_empty() || SELF_RECEIVERS.contains(bus) {
        return None;
    }
    Some(format!("{bus}/{event}"))
}

/// Endpoint for `$on('event', handler)`: the callback itself, or the
/// handler reference it passes on to
fn listener(call: Node, handler: Node, code: &str, channel: String) -> Option<Endpoint> {
    if FUNCTION_KINDS.contains(&handler.kind()) {
        let body_start = handler
            .child_by_field_name("body")
            .map_or(handler.end_byte(), |body| body.start_byte());
        return Some(Endpoint {
            channel,
            range: node_range(handler),
            signature: first_line(&code[call.start_byte()..body_start]),
            delegate: None,
            kind: SymbolKind::Method,
        });
    }
    if !matches!(handler.kind(), "identifier" | "member_expression") {
        return None;
    }
    let reference = &code[handler.byte_range()];
    Some(Endpoint {
        channel,
        range: node_range(handler),
        signature: first_line(&code[call.byte_range()]),
        delegate: Some(reference.to_string()),
        kind: SymbolKind::Method,
    })
}

/// Actions and mutations of every store in the tree: the options of
/// `new Vuex.Store({...})`/`createStore({...})`, and module objects
/// (`{ state, mutations, actions }`). Namespaced modules are skipped: their
/// registered name lives in another file.
fn store_endpoints(root: Node, code: &str) -> Vec<Endpoint> {
    let mut endpoints = Vec::new();
    let mut seen = HashSet::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));

        let options = match node.kind() {
            "new_expression" | "call_expression" => store_options(node, root, code),
            "object" if is_module_object(node, code) => Some(node),
            _ => None,
        };
        let Some(options) = options else {
            continue;
        };
        if is_namespaced(options, code) || !seen.insert(options.id()) {
            continue;
        }
        for section in STORE_SECTIONS {
            let Some(members) = section_object(options, section, root, code) else {
                continue;
            };
            if !seen.insert(members.id()) {
                continue;
            }
            endpoints.extend(store_members(members, code, section));
        }
    }
    endpoints
}

/// Options object of `new Vuex.Store(options)` or `createStore(options)`
fn store_options<'tree>(node: Node<'tree>, root: Node<'tree>, code: &str) -> Option<Node<'tree>> {
    let field = if node.kind() == "new_expression" {
        "constructor"
    } else {
        "function"
    };
    let callee = &code[node.child_by_field_name(field)?.byte_range()];
    let name = callee.rsplit('.').next().unwrap_or(callee);
    let is_store = (node.kind() == "new_expression" && name == "Store") || name == "createStore";
    if !is_store {
        return None;
    }
    let arguments = node.child_by_field_name("arguments")?;
    let mut cursor = arguments.walk();
    let first = arguments.named_children(&mut cursor).next()?;
    object_value(first, root, code)
}

/// An object literal shaped like a Vuex module: `state` beside `actions`
/// or `mutations`
fn is_module_object(object: Node, code: &str) -> bool {
    let keys = object_keys(object, code);
    let has_section = keys.iter().any(|k| k == "actions" || k == "mutations");
    has_section && keys.iter().any(|k| k == "state")
}

fn is_namespaced(options: Node, code: &str) -> bool {
    let mut cursor = options.walk();
    let entries: Vec<Node> = options.named_children(&mut cursor).collect();
    entries.into_iter().any(|entry| {
        entry.kind() == "pair"
            && key_name(entry, code).as_deref() == Some("namespaced")
            && entry
                .child_by_field_name("value")
                .is_some_and(|value| &code[value.byte_range()] == "true")
    })
}

fn object_keys(object: Node, code: &str) -> Vec<String> {
    let mut cursor = object.walk();
    let entries: Vec<Node> = object.named_children(&mut cursor).collect();
    entries
        .into_iter()
        .filter_map(|entry| {
            if entry.kind() == "shorthand_property_identifier" {
                return Some(code[entry.byte_range()].to_string());
            }
            key_name(entry, code)
        })
        .collect()
}

/// The object a store section holds: `actions: { ... }`, or the
/// same-file object `actions` names (`{ actions }`, `actions: rootActions`)
fn section_object<'tree>(
    options: Node<'tree>,
    section: &str,
    root: Node<'tree>,
    code: &str,
) -> Option<Node<'tree>> {
    let mut cursor = options.walk();
    let entries: Vec<Node> = options.named_children(&mut cursor).collect();
    let entry = entries.into_iter().find(|entry| {
        if entry.kind() == "shorthand_property_identifier" {
            return &code[entry.byte_range()] == section;
        }
        entry.kind() == "pair" && key_name(*entry, code).as_deref() == Some(section)
    })?;
    if entry.kind() == "shorthand_property_identifier" {
        return declared_object(root, &code[entry.byte_range()], code);
    }
    object_value(entry.child_by_field_name("value")?, root, code)
}

/// An object literal, or the same-file object an identifier is bound to
fn object_value<'tree>(value: Node<'tree>, root: Node<'tree>, code: &str) -> Option<Node<'tree>> {
    if value.kind() == "object" {
        return Some(value);
    }
    if value.kind() != "identifier" {
        return None;
    }
    declared_object(root, &code[value.byte_range()], code)
}

/// The object literal `const name = { ... }` binds, anywhere in the file
fn declared_object<'tree>(root: Node<'tree>, name: &str, code: &str) -> Option<Node<'tree>> {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
        if node.kind() != "variable_declarator" {
            continue;
        }
        let Some(binding) = node.child_by_field_name("name") else {
            continue;
        };
        if &code[binding.byte_range()] != name {
            continue;
        }
        let value = node.child_by_field_name("value");
        if let Some(object) = value.filter(|v| v.kind() == "object") {
            return Some(object);
        }
    }
    None
}

/// Endpoints for the functions of a store section
fn store_members(members: Node, code: &str, section: &str) -> Vec<Endpoint> {
    let mut cursor = members.walk();
    let entries: Vec<Node> = members.named_children(&mut cursor).collect();
    entries
        .into_iter()
        .filter_map(|entry| {
            let body = function_body(entry)?;
            let name = key_name(entry, code)?;
            Some(Endpoint {
                channel: format!("{section}/{name}"),
                range: node_range(entry),
                signature: first_line(&code[entry.start_byte()..body.start_byte()]),
                delegate: None,
                kind: SymbolKind::Function,
            })
        })
        .collect()
}

/// Body of `name() {}` or `name: function () {}` / `name: () => {}`
fn function_body(entry: Node) -> Option<Node> {
    if entry.kind() == "method_definition" {
        return entry.child_by_field_name("body");
    }
    if entry.kind() != "pair" {
        return None;
    }
    let value = entry.child_by_field_name("value")?;
    if !FUNCTION_KINDS.contains(&value.kind()) {
        return None;
    }
    value.child_by_field_name("body")
}

/// Plain name of a pair key or method name; computed keys have none
fn key_name(entry: Node, code: &str) -> Option<String> {
    let key = entry
        .child_by_field_name("key")
        .or_else(|| entry.child_by_field_name("name"))?;
    if key.kind() == "string" {
        return string_value(key, code);
    }
    let is_plain = matches!(key.kind(), "property_identifier" | "identifier");
    is_plain.then(|| code[key.byte_range()].to_string())
}

/// Text of a string literal, or of a template literal without substitutions
fn string_value(node: Node, code: &str) -> Option<String> {
    let text = &code[node.byte_range()];
    let quotes: &[char] = match node.kind() {
        "string" => &['\'', '"'],
        "template_string" if !text.contains("${") => &['`'],
        _ => return None,
    };
    let value = text.trim_matches(quotes);
    (!value.is_empty()).then(|| value.to_string())
}

impl Channels {
    /// The channel a call at `range` sends on, if any
    pub(crate) fn channel_at(&self, range: Range) -> Option<&str> {
        let at = (range.start_line, range.start_column);
        self.sends
            .iter()
            .find(|send| send.at == at)
            .map(|send| send.channel.as_str())
    }

    /// The innermost endpoint holding the start of `range`
    pub(crate) fn endpoint_at(&self, range: Range) -> Option<&Endpoint> {
        let at = (range.start_line, range.start_column);
        self.endpoints
            .iter()
            .filter(|endpoint| contains(endpoint.range, at))
            .min_by_key(|endpoint| span(endpoint.range))
    }

    #[cfg(test)]
    pub(crate) fn endpoints(&self) -> &[Endpoint] {
        &self.endpoints
    }

    /// Whether `range` is exactly a Vuex action or mutation
    pub(crate) fn is_store_function(&self, range: Range) -> bool {
        self.endpoints
            .iter()
            .any(|endpoint| endpoint.kind == SymbolKind::Function && endpoint.range == range)
    }

    /// Whether a call at `range` is a send or sits in an endpoint: the
    /// method-call side reports it, owned, in its new form
    pub(crate) fn claims(&self, range: Range) -> bool {
        self.channel_at(range).is_some() || self.endpoint_at(range).is_some()
    }

    /// Plain calls that keep their form
    pub(crate) fn unclaimed<'a>(
        &self,
        calls: Vec<(&'a str, &'a str, Range)>,
    ) -> Vec<(&'a str, &'a str, Range)> {
        calls
            .into_iter()
            .filter(|(_, _, range)| !self.claims(*range))
            .collect()
    }

    /// Method calls with channel sends rewritten and calls inside endpoints
    /// handed to them, plus the claimed plain calls and listener delegates
    pub(crate) fn merge(
        &self,
        plain: Vec<(&str, &str, Range)>,
        methods: Vec<MethodCall>,
    ) -> Vec<MethodCall> {
        let claimed = plain
            .into_iter()
            .filter(|(_, _, range)| self.claims(*range))
            .map(|(caller, callee, range)| MethodCall::new(caller, callee, range));

        let mut seen = HashSet::new();
        let mut calls = Vec::new();
        for call in methods.into_iter().chain(claimed) {
            let call = self.rewrite(call);
            let bare = call
                .method_name
                .rsplit('.')
                .next()
                .unwrap_or_default()
                .to_string();
            let key = (
                call.caller.clone(),
                bare,
                call.range.start_line,
                call.range.start_column,
            );
            if seen.insert(key) {
                calls.push(call);
            }
        }
        calls.extend(self.delegate_calls());
        calls
    }

    /// A call in its channel form, owned by its innermost endpoint
    pub(crate) fn rewrite(&self, mut call: MethodCall) -> MethodCall {
        if let Some(endpoint) = self.endpoint_at(call.range) {
            call.caller = endpoint.channel.clone();
            call.caller_range = Some(endpoint.range);
        }
        if let Some(channel) = self.channel_at(call.range) {
            call.method_name = channel.to_string();
            call.receiver = None;
            call.is_static = false;
        }
        call
    }

    /// Listener-to-handler calls: `$bus.$on('login', this.onLogin)` calls
    /// `onLogin` from `$bus/login`
    pub(crate) fn delegate_calls(&self) -> Vec<MethodCall> {
        self.endpoints
            .iter()
            .filter_map(|endpoint| {
                let reference = endpoint.delegate.as_deref()?;
                let call = match reference.rsplit_once('.') {
                    Some((receiver, method)) => {
                        MethodCall::new(&endpoint.channel, method, endpoint.range)
                            .with_receiver(receiver)
                    }
                    None => MethodCall::new(&endpoint.channel, reference, endpoint.range),
                };
                Some(call.with_caller_range(endpoint.range))
            })
            .collect()
    }

    /// Endpoint symbols: members of the owning component when there is
    /// one, module-level functions otherwise
    pub(crate) fn symbols(&self, file_id: FileId, counter: &mut SymbolCounter) -> Vec<Symbol> {
        self.endpoints
            .iter()
            .map(|endpoint| {
                let scope = match (&self.owner, endpoint.kind) {
                    (Some(owner), SymbolKind::Method) => ScopeContext::ClassMember {
                        class_name: Some(owner.as_str().into()),
                    },
                    _ => ScopeContext::Module,
                };
                Symbol::new(
                    counter.next_id(),
                    endpoint.channel.as_str(),
                    endpoint.kind,
                    file_id,
                    endpoint.range,
                )
                .with_signature(endpoint.signature.as_str())
                .with_visibility(Visibility::Public)
                .with_scope(scope)
            })
            .collect()
    }
}

fn start_of(node: Node) -> (u32, u16) {
    let start = node.start_position();
    (start.row as u32, start.column as u16)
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

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan_ts(code: &str, owner: Option<&str>) -> Option<Channels> {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
            .unwrap();
        scan_source(&mut parser, code, owner)
    }

    fn channels_named(channels: &Channels) -> Vec<&str> {
        channels
            .endpoints()
            .iter()
            .map(|e| e.channel.as_str())
            .collect()
    }

    #[test]
    fn channel_names_are_recognized() {
        for name in [
            "$bus/login",
            "EventBus/user:updated",
            "UserCard@save",
            "UserCard@update:modelValue",
            "actions/populate",
            "mutations/POPULATE",
        ] {
            assert!(is_channel_name(name), "{name}");
        }
        for name in [
            "save",
            "a.b",
            "user@example",
            "a::b",
            "/x",
            "$bus/",
            "a.b/c",
        ] {
            assert!(!is_channel_name(name), "{name}");
        }
    }

    #[test]
    fn component_events_are_camelized() {
        assert_eq!(component_channel("Card", "my-event"), "Card@myEvent");
        assert_eq!(
            component_channel("Card", "update:model-value"),
            "Card@update:modelValue"
        );
    }

    #[test]
    fn bus_sends_and_listeners_are_found() {
        let code = r#"
export default {
    mounted() {
        this.$bus.$on('login', function () {
            refresh();
        });
        this.$root.$bus.$on('logout', this.onLogout);
        this.$parent.$emit('ignored');
    },
    methods: {
        signOut() {
            this.$bus.$emit('logout');
        },
    },
};
"#;
        let channels = scan_ts(code, None).unwrap();
        assert_eq!(channels_named(&channels), ["$bus/login", "$bus/logout"]);

        let logout = &channels.endpoints()[1];
        assert_eq!(logout.delegate.as_deref(), Some("this.onLogout"));
        let delegate = &channels.delegate_calls()[0];
        assert_eq!(delegate.caller, "$bus/logout");
        assert_eq!(delegate.method_name, "onLogout");
        assert_eq!(delegate.receiver.as_deref(), Some("this"));

        let sends: Vec<&str> = channels.sends.iter().map(|s| s.channel.as_str()).collect();
        assert_eq!(sends, ["$bus/logout"]);
    }

    #[test]
    fn component_events_need_an_owner() {
        let code = "export default { methods: { save() { this.$emit('save-done'); this.$on('reset', () => {}); } } };";
        assert!(scan_ts(code, None).is_none());

        let channels = scan_ts(code, Some("SaveButton")).unwrap();
        assert_eq!(channels.sends[0].channel, "SaveButton@saveDone");
        assert_eq!(channels_named(&channels), ["SaveButton@reset"]);
    }

    #[test]
    fn setup_emits_are_component_events() {
        let code = "const emit = defineEmits(['close']);\nfunction close() { emit('close'); }";
        let channels = scan_ts(code, Some("Dialog")).unwrap();
        assert_eq!(channels.sends[0].channel, "Dialog@close");

        // Without `defineEmits` or a destructured `emit`, `emit` is just a function
        let code = "function close() { emit('close'); }";
        assert!(scan_ts(code, Some("Dialog")).is_none());
    }

    #[test]
    fn vuex_store_members_and_sends_are_found() {
        let code = r#"
import Vuex from 'vuex';

const mutations = {
    POPULATE(state, data) {},
};

const actions = {
    populate({ commit }, data) {
        commit('POPULATE', data);
    },
    toggle: function ({ dispatch }) {
        dispatch('populate', {});
    },
    [COMPUTED]() {},
};

function commit(message) {}
commit('not-vuex');

export default new Vuex.Store({ state: {}, mutations, actions });
"#;
        let channels = scan_ts(code, None).unwrap();
        let mut endpoints = channels_named(&channels);
        endpoints.sort_unstable();
        assert_eq!(
            endpoints,
            ["actions/populate", "actions/toggle", "mutations/POPULATE"]
        );

        let mut sends: Vec<&str> = channels.sends.iter().map(|s| s.channel.as_str()).collect();
        sends.sort_unstable();
        assert_eq!(sends, ["actions/populate", "mutations/POPULATE"]);
    }

    #[test]
    fn store_calls_from_components_are_sends() {
        let code = "export default { created() { this.$store.dispatch('populate'); store.commit('RESET'); this.repo.commit('x'); } };";
        let channels = scan_ts(code, None).unwrap();
        let sends: Vec<&str> = channels.sends.iter().map(|s| s.channel.as_str()).collect();
        assert_eq!(sends.len(), 2);
        assert!(sends.contains(&"actions/populate") && sends.contains(&"mutations/RESET"));
    }

    #[test]
    fn modules_count_unless_namespaced() {
        let plain = "export default { state: {}, actions: { load() {} } };";
        assert_eq!(
            channels_named(&scan_ts(plain, None).unwrap()),
            ["actions/load"]
        );

        let namespaced =
            "export default { namespaced: true, state: {}, actions: { load() { commit('X'); } } };";
        assert!(scan_ts(namespaced, None).is_none());
    }

    #[test]
    fn calls_in_endpoints_are_rewritten() {
        let code = "const actions = { populate({ commit }) { commit('POPULATE'); helper(); } };\nexport default new Vuex.Store({ state: {}, actions });";
        let channels = scan_ts(code, None).unwrap();
        let at = |text: &str| {
            let column = code.find(text).unwrap() as u16;
            Range::new(0, column, 0, column + text.len() as u16)
        };
        let commit_at = at("commit('POPULATE')");
        let helper_at = at("helper()");
        let plain = vec![
            ("actions", "commit", commit_at),
            ("actions", "helper", helper_at),
        ];
        assert!(channels.unclaimed(plain.clone()).is_empty());

        let calls = channels.merge(plain, Vec::new());
        let names: Vec<(&str, &str)> = calls
            .iter()
            .map(|c| (c.caller.as_str(), c.method_name.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("actions/populate", "mutations/POPULATE"),
                ("actions/populate", "helper")
            ]
        );
    }
}
