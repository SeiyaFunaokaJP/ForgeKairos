//! ADR-F68, ADR-F109: what the symbol index can tell about the name at a place in C and C++ code,
//! for when the language server has no answer or only knows a declaration. "Go to definition" and
//! its relatives in the editor and the AI's tools go by it.

use std::{ops::Range, time::Duration};

use anyhow::Result;
use collections::{HashMap, HashSet};
use futures::{FutureExt as _, StreamExt as _, future::Shared};
use gpui::{App, AsyncApp, Context, Entity, Task, WeakEntity};
use language::{
    Bias, Buffer, BufferSnapshot, CharKind, Node, OffsetRangeExt as _, Point, ToOffset as _,
    ToPoint as _,
};
use settings::Settings as _;
use util::ResultExt as _;

use crate::{
    Location, LocationLink, Project, ProjectPath,
    lsp_store::result_buffers::LocationsAnswer,
    project_settings::ProjectSettings,
    symbol_index_store::{
        CallKind, ChainRootOrigin, DefinitionKind, IndexedAssignment, IndexedDefinition,
        MAX_CALLERS_LIMIT, MemberSummary, MemberSummaryKind, SourceLanguage, SymbolIndexStatus,
        TypeHoverSubject, TypeRef, sort_by_distance, sort_definitions_by_distance,
    },
};

/// More candidates than this are not opened; a name this common is better
/// searched for.
pub const MAX_CANDIDATES: usize = 64;

/// On a remote host, each candidate's file is a round trip.
const MAX_CONCURRENT_OPENS: usize = 8;

/// How far past a name to look for the end of its declaration.
const MAX_DECLARATION_LENGTH: usize = 4096;

/// How many functions stored into a member are looked up; a member such as `open` can be
/// assigned in thousands of places.
const MAX_ASSIGNED_FUNCTIONS: usize = 64;

/// How many struct types with a member of the same name are told apart from the one asked about.
const MAX_RESOLVED_CONTAINERS: usize = 16;

/// How many files [`references_by_name`] opens.
const MAX_REFERENCE_FILES: usize = 200;

/// How long [`definitions_completed_by_index`] waits for the language server alone. Shorter
/// than what the AI's tools wait for an answer.
const LANGUAGE_SERVER_PATIENCE: Duration = Duration::from_secs(10);

/// The index's definitions of the name asked about.
pub type SharedDefinitions = Shared<Task<Vec<IndexedDefinition>>>;

/// A name in a C or C++ buffer that the index can be asked about.
pub struct IndexQuery {
    name: String,
    near: Option<ProjectPath>,
    pub origin: Location,
    position: text::Anchor,
    language: SourceLanguage,
    context: NameContext,
}

/// What the syntax around a name says it can be. The index knows names only, and in C one name
/// can be a function, a type and a member at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NameContext {
    /// `foo(...)`
    Call,
    /// `a->foo`, `.foo =` and a member's own declaration.
    Member,
    /// `struct foo`, and the kinds of definition it can mean.
    Tag(&'static [DefinitionKind]),
    /// `foo_t`
    Type,
    Other,
}

/// A place the index knows, not opened yet.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct IndexTarget {
    pub path: ProjectPath,
    pub name_range: Range<Point>,
}

impl From<IndexedDefinition> for IndexTarget {
    fn from(definition: IndexedDefinition) -> Self {
        Self {
            path: definition.path,
            name_range: definition.name_range,
        }
    }
}

fn source_language(buffer: &Buffer) -> Option<SourceLanguage> {
    match buffer.language()?.name().as_ref() {
        "C" => Some(SourceLanguage::C),
        "C++" => Some(SourceLanguage::Cpp),
        _ => None,
    }
}

/// The identifier at `position`, for C and C++ buffers only.
pub fn index_query(
    buffer: &Entity<Buffer>,
    position: text::Anchor,
    cx: &App,
) -> Option<IndexQuery> {
    let buffer_ref = buffer.read(cx);
    let language = source_language(buffer_ref)?;
    let snapshot = buffer_ref.snapshot();
    let offset = position.to_offset(&snapshot);
    let (range, kind) = snapshot.surrounding_word(offset, None);
    if kind != Some(CharKind::Word) || range.is_empty() {
        return None;
    }
    let name = snapshot.text_for_range(range.clone()).collect::<String>();
    if name.starts_with(|character: char| character.is_ascii_digit()) {
        return None;
    }
    if is_in_comment_or_string(&snapshot, range.clone()) {
        return None;
    }
    let context = name_context(&snapshot, range.clone());
    let near = buffer_ref.file().map(|file| ProjectPath {
        worktree_id: file.worktree_id(cx),
        path: file.path().clone(),
    });
    Some(IndexQuery {
        name,
        near,
        origin: Location {
            buffer: buffer.clone(),
            range: snapshot.anchor_after(range.start)..snapshot.anchor_before(range.end),
        },
        position,
        language,
        context,
    })
}

fn name_context(snapshot: &BufferSnapshot, range: Range<usize>) -> NameContext {
    snapshot
        .syntax_layers_for_range(range.clone(), false)
        .find_map(|layer| {
            let node = layer
                .node()
                .descendant_for_byte_range(range.start, range.end)?;
            let parent = node.parent()?;
            let is_field = |field: &str| {
                parent
                    .child_by_field_name(field)
                    .is_some_and(|child| child.id() == node.id())
            };
            match node.kind() {
                "field_identifier" => Some(NameContext::Member),
                "identifier" if parent.kind() == "call_expression" && is_field("function") => {
                    Some(NameContext::Call)
                }
                "type_identifier" => {
                    let kinds = parent
                        .kind()
                        .strip_suffix("_specifier")
                        .filter(|_| is_field("name"))
                        .and_then(tag_kinds);
                    Some(kinds.map_or(NameContext::Type, NameContext::Tag))
                }
                _ => None,
            }
        })
        .unwrap_or(NameContext::Other)
}

/// What a name after `keyword` can be defined as.
fn tag_kinds(keyword: &str) -> Option<&'static [DefinitionKind]> {
    match keyword {
        "struct" => Some(&[DefinitionKind::Struct, DefinitionKind::Class]),
        // `enum class name;` as well.
        "class" => Some(&[
            DefinitionKind::Struct,
            DefinitionKind::Class,
            DefinitionKind::Enum,
        ]),
        "union" => Some(&[DefinitionKind::Union]),
        "enum" => Some(&[DefinitionKind::Enum]),
        _ => None,
    }
}

fn is_type_kind(kind: DefinitionKind) -> bool {
    match kind {
        DefinitionKind::Struct
        | DefinitionKind::Union
        | DefinitionKind::Enum
        | DefinitionKind::Class
        | DefinitionKind::Typedef => true,
        DefinitionKind::Function
        | DefinitionKind::Method
        | DefinitionKind::Macro
        | DefinitionKind::FunctionMacro
        | DefinitionKind::EnumConstant
        | DefinitionKind::Variable => false,
    }
}

impl NameContext {
    /// Leaves out the namesakes that a name in this place cannot mean.
    fn retain_possible(self, definitions: &mut Vec<IndexedDefinition>, language: SourceLanguage) {
        match self {
            NameContext::Call => definitions.retain(|definition| match definition.kind {
                DefinitionKind::Function
                | DefinitionKind::Method
                | DefinitionKind::Macro
                | DefinitionKind::FunctionMacro
                | DefinitionKind::Variable => true,
                // `Point(1, 2)` makes a value of the type in C++.
                kind => language == SourceLanguage::Cpp && is_type_kind(kind),
            }),
            // A macro can stand for a member (`#define f_dentry f_path.dentry`).
            NameContext::Member => definitions.retain(|definition| {
                definition.kind == DefinitionKind::Method || definition.kind.is_macro()
            }),
            NameContext::Tag(kinds) => {
                definitions.retain(|definition| kinds.contains(&definition.kind));
            }
            NameContext::Type => {
                // Code the grammar cannot follow (an unknown macro) can make other names look
                // like types.
                let is_possible = |kind: DefinitionKind| is_type_kind(kind) || kind.is_macro();
                if definitions
                    .iter()
                    .any(|definition| is_possible(definition.kind))
                {
                    definitions.retain(|definition| is_possible(definition.kind));
                }
                // `typedef struct a { ... } a;` is one place, not two.
                let tags = definitions
                    .iter()
                    .filter(|definition| {
                        is_type_kind(definition.kind) && definition.kind != DefinitionKind::Typedef
                    })
                    .map(|definition| (definition.path.clone(), definition.name_range.clone()))
                    .collect::<Vec<_>>();
                definitions.retain(|definition| {
                    definition.kind != DefinitionKind::Typedef
                        || !tags.iter().any(|(path, name_range)| {
                            *path == definition.path && overlaps(name_range, &definition.item_range)
                        })
                });
            }
            NameContext::Other => {}
        }
    }
}

/// Whether `range` is in a comment, or in a string literal other than an `#include`'s path:
/// a word there is prose, and a definition of the same name found by name alone would be a
/// jump to something unrelated. An `#include`'s path keeps the fallback it always had.
fn is_in_comment_or_string(snapshot: &BufferSnapshot, range: Range<usize>) -> bool {
    for layer in snapshot.syntax_layers_for_range(range.clone(), false) {
        let Some(mut node) = layer
            .node()
            .descendant_for_byte_range(range.start, range.end)
        else {
            continue;
        };
        let mut in_string = false;
        loop {
            match node.kind() {
                "comment" => return true,
                "string_literal"
                | "raw_string_literal"
                | "char_literal"
                | "concatenated_string" => in_string = true,
                "preproc_include" => {
                    in_string = false;
                    break;
                }
                _ => {}
            }
            match node.parent() {
                Some(parent) => node = parent,
                None => break,
            }
        }
        if in_string {
            return true;
        }
    }
    false
}

impl IndexQuery {
    /// How long the language server has to answer before the index does.
    pub fn language_server_timeout(&self, cx: &App) -> Duration {
        self.near
            .as_ref()
            .map(|near| ProjectSettings::get(Some(near.into()), cx))
            .unwrap_or_else(|| ProjectSettings::get_global(cx))
            .symbol_index
            .language_server_timeout
    }

    pub fn request_definitions(
        &self,
        project: &Project,
        timeout: Duration,
        cx: &mut Context<Project>,
    ) -> SharedDefinitions {
        let definitions = project.symbol_index_store().update(cx, |store, cx| {
            store.definitions(&self.name, self.near.clone(), cx)
        });
        cx.spawn(async move |_, cx| within(timeout, definitions, cx).await)
            .shared()
    }

    /// Whether `locations`, a language server's answer, are only the name asked about.
    ///
    /// clangd without the file's compile flags (no `compile_commands.json`) cannot find a
    /// function from a header it cannot resolve, takes the call for an implicit declaration and
    /// answers with the name under the cursor itself.
    ///
    /// A call is the only place where C has an implicit declaration. Elsewhere, an answer with
    /// the name itself is right: the name is that of a local variable, a parameter or a field
    /// being declared, which the index does not hold, and the index's namesakes are other
    /// things.
    pub fn is_implicit_declaration<'a>(
        &self,
        locations: impl IntoIterator<Item = &'a Location>,
        cx: &App,
    ) -> bool {
        self.context == NameContext::Call
            && locations
                .into_iter()
                .all(|location| points_at(location, &self.origin, cx))
    }

    /// Where the function around the name declares it, if it is a variable or a parameter there.
    fn local_target(&self, cx: &App) -> Option<IndexTarget> {
        let path = self.near.clone()?;
        let snapshot = self.origin.buffer.read(cx).snapshot();
        let declaration = local_declaration(&snapshot, self.origin.range.to_offset(&snapshot))?;
        Some(IndexTarget {
            path,
            name_range: declaration.to_point(&snapshot),
        })
    }
}

/// Whether `location` is where `origin` already is.
fn points_at(location: &Location, origin: &Location, cx: &App) -> bool {
    if location.buffer != origin.buffer {
        return false;
    }
    let snapshot = origin.buffer.read(cx).snapshot();
    let target = location.range.to_offset(&snapshot);
    let origin = origin.range.to_offset(&snapshot);
    target.start <= origin.end && origin.start <= target.end
}

#[derive(Default)]
pub struct TargetsFromIndex {
    /// The closest to the cursor first.
    pub targets: Vec<IndexTarget>,
    /// There is one target, and nothing else in the project the name could mean here.
    pub are_certain: bool,
    /// The one target is where the function around the name declares it, which is not a guess
    /// by name.
    pub is_local: bool,
}

impl TargetsFromIndex {
    fn local(target: IndexTarget) -> Self {
        Self {
            targets: vec![target],
            are_certain: true,
            is_local: true,
        }
    }
}

pub async fn targets_from_index(
    project: &WeakEntity<Project>,
    query: &IndexQuery,
    definitions: SharedDefinitions,
    timeout: Duration,
    cx: &mut AsyncApp,
) -> TargetsFromIndex {
    if let Some(target) = cx.update(|cx| query.local_target(cx)) {
        return TargetsFromIndex::local(target);
    }
    if query.context == NameContext::Member {
        let found = member_targets(project, query, timeout, cx).await;
        if !found.targets.is_empty() {
            return found;
        }
    }
    let mut definitions = definitions.await;
    query
        .context
        .retain_possible(&mut definitions, query.language);
    // Like a language server, go to the function's body rather than also
    // listing its prototype in a header; declarations only stand in for a
    // definition the index does not have.
    if definitions
        .iter()
        .any(|definition| !definition.is_declaration)
    {
        definitions.retain(|definition| !definition.is_declaration);
    }
    let are_certain = is_only_meaning(project, query, &definitions, cx);
    TargetsFromIndex {
        targets: nearest_first(definitions, query, cx).await,
        are_certain,
        is_local: false,
    }
}

/// Whether the one definition in `definitions` is what the name under the cursor means, as far
/// as can be told without a language server.
fn is_only_meaning(
    project: &WeakEntity<Project>,
    query: &IndexQuery,
    definitions: &[IndexedDefinition],
    cx: &mut AsyncApp,
) -> bool {
    let [definition] = definitions else {
        return false;
    };
    if definition.is_declaration || definition.is_static {
        return false;
    }
    // Another source file's macro is not visible here, unlike its functions.
    if definition.kind.is_macro()
        && Some(&definition.path) != query.near.as_ref()
        && !is_header(&definition.path)
    {
        return false;
    }
    project
        .read_with(cx, |project, cx| {
            // While the index is being built, others may be missing.
            if !is_index_complete(project, query, cx) {
                return false;
            }
            let snapshot = query.origin.buffer.read(cx).snapshot();
            let origin = query.origin.range.to_offset(&snapshot);
            match query.context {
                NameContext::Call => {
                    definition.kind != DefinitionKind::Method
                        && is_declared_in_function(&snapshot, origin.clone()) == Some(false)
                        && !(query.language == SourceLanguage::Cpp
                            && is_in_member_function(&snapshot, origin))
                }
                // From a definition, language servers go elsewhere.
                NameContext::Tag(_) | NameContext::Type => {
                    is_type_kind(definition.kind)
                        && !is_name_of_definition(&snapshot, origin.clone())
                        && !is_template_parameter(&snapshot, origin)
                }
                NameContext::Member | NameContext::Other => false,
            }
        })
        .unwrap_or(false)
}

fn is_index_complete(project: &Project, query: &IndexQuery, cx: &App) -> bool {
    query.near.as_ref().is_some_and(|near| {
        matches!(
            project
                .symbol_index_store()
                .read(cx)
                .status(near.worktree_id),
            SymbolIndexStatus::Ready { .. }
        )
    })
}

/// Whether the function around `range` has a variable or a parameter of the same name: a
/// function pointer, which a function elsewhere can share its name with. `None` outside of
/// functions, and where the grammar could not make one out.
fn is_declared_in_function(snapshot: &BufferSnapshot, range: Range<usize>) -> Option<bool> {
    let name = snapshot.text_for_range(range.clone()).collect::<String>();
    snapshot
        .syntax_layers_for_range(range.clone(), false)
        .find_map(|layer| {
            let mut node = layer
                .node()
                .descendant_for_byte_range(range.start, range.end)?;
            let mut function = None;
            while let Some(parent) = node.parent() {
                node = parent;
                if node.kind() == "function_definition" {
                    function = Some(node);
                }
            }
            let mut unvisited = vec![function?];
            while let Some(node) = unvisited.pop() {
                let mut cursor = node.walk();
                // Declarators nest, and only the outermost tells a function from a variable.
                let is_declaration = !node.kind().ends_with("_declarator");
                let declares_name = is_declaration
                    && node
                        .children_by_field_name("declarator", &mut cursor)
                        .filter_map(declared_object)
                        .any(|object| {
                            snapshot
                                .text_for_range(object.byte_range())
                                .equals_str(&name)
                        });
                if declares_name {
                    return Some(true);
                }
                unvisited.extend(node.named_children(&mut cursor));
            }
            Some(false)
        })
}

/// Whether an unqualified call at `range` can be of a member: one inherited from a library's
/// class, or declared in a header that the index reads as C, is unknown to the index.
fn is_in_member_function(snapshot: &BufferSnapshot, range: Range<usize>) -> bool {
    snapshot
        .syntax_layers_for_range(range.clone(), false)
        .any(|layer| {
            let mut node = layer
                .node()
                .descendant_for_byte_range(range.start, range.end);
            while let Some(current) = node {
                if matches!(
                    current.kind(),
                    "class_specifier" | "struct_specifier" | "union_specifier"
                ) {
                    return true;
                }
                if current.kind() == "function_definition" {
                    let mut declarator = current.child_by_field_name("declarator");
                    while let Some(inner) = declarator {
                        if inner.kind() == "qualified_identifier" {
                            return true;
                        }
                        declarator = inner.child_by_field_name("declarator").or_else(|| {
                            (inner.kind() == "reference_declarator")
                                .then(|| inner.named_child(0))
                                .flatten()
                        });
                    }
                }
                node = current.parent();
            }
            false
        })
}

/// Whether a template around `range` has a parameter of the same name.
fn is_template_parameter(snapshot: &BufferSnapshot, range: Range<usize>) -> bool {
    let name = snapshot.text_for_range(range.clone()).collect::<String>();
    snapshot
        .syntax_layers_for_range(range.clone(), false)
        .any(|layer| {
            let mut node = layer
                .node()
                .descendant_for_byte_range(range.start, range.end);
            while let Some(current) = node {
                if let Some(parameters) = current
                    .child_by_field_name("template_parameters")
                    .or_else(|| current.child_by_field_name("parameters"))
                    .filter(|parameters| parameters.kind() == "template_parameter_list")
                {
                    let mut cursor = parameters.walk();
                    let has_name = parameters.named_children(&mut cursor).any(|parameter| {
                        let mut cursor = parameter.walk();
                        parameter.named_children(&mut cursor).any(|child| {
                            child.kind() == "type_identifier"
                                && snapshot
                                    .text_for_range(child.byte_range())
                                    .equals_str(&name)
                        })
                    });
                    if has_name {
                        return true;
                    }
                }
                node = current.parent();
            }
            false
        })
}

/// The name in `declarator`, unless it is that of a function.
fn declared_object(declarator: Node) -> Option<Node> {
    declared_name(declarator).and_then(|(name, is_function)| (!is_function).then_some(name))
}

/// The name in `declarator`, and whether it is that of a function.
fn declared_name(declarator: Node) -> Option<(Node, bool)> {
    let mut node = declarator;
    let mut is_function = false;
    loop {
        match node.kind() {
            "identifier" => return Some((node, is_function)),
            "function_declarator" => is_function = true,
            "parenthesized_declarator" => {}
            _ => is_function = false,
        }
        node = node
            .child_by_field_name("declarator")
            .or_else(|| node.named_child(0))?;
    }
}

/// Where the variable or parameter that the name at `range` means is declared, when the
/// function around it does so. `None` for any other name, and for one that the function only
/// declares to be somewhere else (`extern`, a prototype).
fn local_declaration(snapshot: &BufferSnapshot, range: Range<usize>) -> Option<Range<usize>> {
    let name = snapshot.text_for_range(range.clone()).collect::<String>();
    snapshot
        .syntax_layers_for_range(range.clone(), false)
        .find_map(|layer| {
            let mut node = layer
                .node()
                .descendant_for_byte_range(range.start, range.end)?;
            if node.kind() != "identifier"
                || node.byte_range() != range
                || node
                    .parent()
                    .is_some_and(|parent| parent.kind() == "qualified_identifier")
            {
                return None;
            }
            while let Some(scope) = node.parent() {
                let inner = node;
                node = scope;
                let mut declared = Vec::new();
                match scope.kind() {
                    "translation_unit" | "declaration_list" | "field_declaration_list" => {
                        return None;
                    }
                    "function_definition" | "lambda_expression" | "catch_clause" => {
                        let parameters = scope.child_by_field_name("parameters").or_else(|| {
                            parameters_of_declarator(scope.child_by_field_name("declarator")?)
                        });
                        if let Some(parameters) = parameters {
                            collect_local_names_in(parameters, snapshot, &mut declared);
                        }
                        // `[size = count()]` declares `size` for the body.
                        if let Some(captures) = scope
                            .child_by_field_name("captures")
                            .filter(|captures| captures.id() != inner.id())
                        {
                            let mut cursor = captures.walk();
                            declared.extend(
                                captures
                                    .named_children(&mut cursor)
                                    .filter(|capture| {
                                        capture.kind() == "lambda_capture_initializer"
                                    })
                                    .filter_map(|capture| capture.child_by_field_name("left"))
                                    .map(|name| LocalName {
                                        name,
                                        is_elsewhere: false,
                                    }),
                            );
                        }
                    }
                    // What is looped over comes before the variable.
                    "for_range_loop"
                        if scope
                            .child_by_field_name("right")
                            .is_none_or(|right| right.id() != inner.id()) =>
                    {
                        if let Some(declarator) = scope.child_by_field_name("declarator") {
                            collect_names_of_declarator(declarator, false, &mut declared);
                        }
                    }
                    _ => {}
                }
                collect_local_names_in(scope, snapshot, &mut declared);
                let nearest = declared
                    .into_iter()
                    .filter(|local| {
                        local.name.start_byte() <= range.start
                            && snapshot
                                .text_for_range(local.name.byte_range())
                                .equals_str(&name)
                    })
                    .max_by_key(|local| local.name.start_byte());
                if let Some(local) = nearest {
                    return (!local.is_elsewhere).then(|| local.name.byte_range());
                }
                if scope.kind() == "function_definition" {
                    return None;
                }
            }
            None
        })
}

struct LocalName<'a> {
    name: Node<'a>,
    /// A function, or `extern`.
    is_elsewhere: bool,
}

/// The names that the children of `scope` declare for the whole of it.
fn collect_local_names_in<'a>(
    scope: Node<'a>,
    snapshot: &BufferSnapshot,
    names: &mut Vec<LocalName<'a>>,
) {
    let mut unvisited = vec![scope];
    while let Some(parent) = unvisited.pop() {
        let mut cursor = parent.walk();
        for child in parent.named_children(&mut cursor) {
            match child.kind() {
                "declaration" | "parameter_declaration" | "optional_parameter_declaration" => {
                    let is_extern = is_extern(child, snapshot);
                    let mut cursor = child.walk();
                    for declarator in child.children_by_field_name("declarator", &mut cursor) {
                        collect_names_of_declarator(declarator, is_extern, names);
                    }
                }
                // What these declare is visible after them too.
                "case_statement" | "labeled_statement" | "condition_clause" | "init_statement"
                | "preproc_if" | "preproc_ifdef" | "preproc_else" | "preproc_elif"
                | "preproc_elifdef" => unvisited.push(child),
                _ => {}
            }
        }
    }
}

fn collect_names_of_declarator<'a>(
    declarator: Node<'a>,
    is_extern: bool,
    names: &mut Vec<LocalName<'a>>,
) {
    let mut node = declarator;
    while matches!(node.kind(), "init_declarator" | "reference_declarator") {
        let Some(inner) = node
            .child_by_field_name("declarator")
            .or_else(|| node.named_child(0))
        else {
            return;
        };
        node = inner;
    }
    if node.kind() == "structured_binding_declarator" {
        let mut cursor = node.walk();
        names.extend(
            node.named_children(&mut cursor)
                .filter(|child| child.kind() == "identifier")
                .map(|name| LocalName {
                    name,
                    is_elsewhere: false,
                }),
        );
    } else if let Some((name, is_function)) = declared_name(node) {
        names.push(LocalName {
            name,
            is_elsewhere: is_function || is_extern,
        });
    }
}

/// The parameters of the function that `declarator` declares, and not those of a function type
/// it returns.
fn parameters_of_declarator(declarator: Node) -> Option<Node> {
    let mut node = declarator;
    let mut parameters = None;
    loop {
        match node.kind() {
            "abstract_function_declarator" | "lambda_declarator" => {
                return node.child_by_field_name("parameters");
            }
            "function_declarator" => parameters = node.child_by_field_name("parameters"),
            "pointer_declarator"
            | "reference_declarator"
            | "parenthesized_declarator"
            | "attributed_declarator" => {}
            _ => return parameters,
        }
        let Some(inner) = node
            .child_by_field_name("declarator")
            .or_else(|| node.named_child(0))
        else {
            return parameters;
        };
        node = inner;
    }
}

fn is_extern(declaration: Node, snapshot: &BufferSnapshot) -> bool {
    let mut cursor = declaration.walk();
    declaration.children(&mut cursor).any(|child| {
        child.kind() == "storage_class_specifier"
            && snapshot
                .text_for_range(child.byte_range())
                .equals_str("extern")
    })
}

/// The closest to the cursor's file first, which decides what is left out of many and where the
/// cursor goes in a list.
async fn nearest_first(
    mut definitions: Vec<IndexedDefinition>,
    query: &IndexQuery,
    cx: &mut AsyncApp,
) -> Vec<IndexTarget> {
    if definitions.len() > 1
        && let Some(near) = query.near.clone()
    {
        let snapshot = query
            .origin
            .buffer
            .read_with(cx, |buffer, _| buffer.snapshot());
        definitions = cx
            .background_executor()
            .spawn(async move {
                sort_definitions_by_distance(&mut definitions, &near, &snapshot.text());
                definitions
            })
            .await;
    }
    definitions.into_iter().map(IndexTarget::from).collect()
}

/// The member under the cursor, found by following the types of what comes before it
/// (`file->f_op->open`).
struct DescribedMember {
    member: MemberSummary,
    /// The file that declares it.
    path: ProjectPath,
    owner: Option<TypeRef>,
    /// None of the types it was found through has a namesake.
    is_only_member: bool,
}

/// `None` when one of the types is not known.
async fn describe_member(
    project: &WeakEntity<Project>,
    query: &IndexQuery,
    timeout: Duration,
    cx: &mut AsyncApp,
) -> Option<DescribedMember> {
    let near = query.near.clone()?;
    let described = project
        .update(cx, |project, cx| {
            let snapshot = query.origin.buffer.read(cx).snapshot();
            let position = query.position.to_point(&snapshot);
            project.symbol_index_store().update(cx, |store, cx| {
                store.describe_type_at(
                    near.clone(),
                    position,
                    Some(snapshot),
                    Some(query.language),
                    1,
                    cx,
                )
            })
        })
        .ok()?;
    let described = within(timeout, described, cx).await?;
    let TypeHoverSubject::Member {
        steps,
        complete: true,
        root_origin,
        ..
    } = described.subject
    else {
        return None;
    };
    let is_only_member = root_origin == Some(ChainRootOrigin::InFile)
        && steps.iter().all(|step| {
            step.owner
                .as_ref()
                .is_none_or(|owner| owner.candidates == 1)
        });
    let step = steps
        .into_iter()
        .last()
        .filter(|step| step.name == query.name)?;
    let member = step.member?;
    let (path, owner) = step
        .owner
        .map_or((None, None), |owner| (owner.path, owner.type_ref));
    Some(DescribedMember {
        member,
        path: path.unwrap_or(near),
        owner,
        is_only_member,
    })
}

/// Where the member under the cursor is declared, or defined for a member function. Empty when
/// that is not known.
async fn member_targets(
    project: &WeakEntity<Project>,
    query: &IndexQuery,
    timeout: Duration,
    cx: &mut AsyncApp,
) -> TargetsFromIndex {
    let Some(described) = describe_member(project, query, timeout, cx).await else {
        return TargetsFromIndex::default();
    };
    let is_method = described.member.kind == MemberSummaryKind::Method;
    if is_method && let Some(class) = &described.owner {
        let definitions = method_definitions(project, query, &class.name, timeout, cx).await;
        if !definitions.is_empty() {
            return TargetsFromIndex {
                targets: nearest_first(definitions, query, cx).await,
                ..TargetsFromIndex::default()
            };
        }
    }
    let are_certain = described.is_only_member
        && !is_method
        && project
            .read_with(cx, |project, cx| is_index_complete(project, query, cx))
            .unwrap_or(false);
    TargetsFromIndex {
        targets: vec![IndexTarget {
            path: described.path,
            name_range: described.member.range,
        }],
        are_certain,
        is_local: false,
    }
}

/// The bodies of the member function `query` names in `class`.
async fn method_definitions(
    project: &WeakEntity<Project>,
    query: &IndexQuery,
    class: &str,
    timeout: Duration,
    cx: &mut AsyncApp,
) -> Vec<IndexedDefinition> {
    let name = format!("{class}::{}", query.name);
    let mut definitions = index_definitions(project, &name, query.near.clone(), timeout, cx).await;
    definitions.retain(|definition| !definition.is_declaration);
    definitions
}

/// Where the name under the cursor is declared: a function's prototypes rather than its body.
/// What is only defined is declared there, unless the cursor is on it.
pub async fn declaration_targets(
    project: &WeakEntity<Project>,
    query: &IndexQuery,
    timeout: Duration,
    cx: &mut AsyncApp,
) -> TargetsFromIndex {
    if let Some(target) = cx.update(|cx| query.local_target(cx)) {
        return TargetsFromIndex::local(target);
    }
    if query.context == NameContext::Member
        && let Some(described) = describe_member(project, query, timeout, cx).await
    {
        return TargetsFromIndex {
            targets: vec![IndexTarget {
                path: described.path,
                name_range: described.member.range,
            }],
            ..TargetsFromIndex::default()
        };
    }
    let mut definitions =
        index_definitions(project, &query.name, query.near.clone(), timeout, cx).await;
    query
        .context
        .retain_possible(&mut definitions, query.language);
    retain_own_static(&mut definitions, query.near.as_ref());
    if definitions
        .iter()
        .any(|definition| definition.is_declaration)
    {
        definitions.retain(|definition| definition.is_declaration);
    } else if query.origin.buffer.read_with(cx, |buffer, _| {
        let snapshot = buffer.snapshot();
        is_name_of_definition(&snapshot, query.origin.range.to_offset(&snapshot))
    }) {
        definitions.clear();
    }
    TargetsFromIndex {
        targets: nearest_first(definitions, query, cx).await,
        ..TargetsFromIndex::default()
    }
}

/// A `static` function hides those of its name in other files from its own file.
fn retain_own_static(definitions: &mut Vec<IndexedDefinition>, file: Option<&ProjectPath>) {
    let is_own_static =
        |definition: &IndexedDefinition| definition.is_static && Some(&definition.path) == file;
    if definitions.iter().any(is_own_static) {
        definitions.retain(is_own_static);
    }
}

/// What the name under the cursor runs: the functions stored into a member that holds a function
/// pointer, or a function's body.
pub async fn implementation_targets(
    project: &WeakEntity<Project>,
    query: &IndexQuery,
    timeout: Duration,
    cx: &mut AsyncApp,
) -> TargetsFromIndex {
    if cx.update(|cx| query.local_target(cx)).is_some() {
        return TargetsFromIndex::default();
    }
    let mut definitions;
    if query.context == NameContext::Member {
        let owner = member_owner(project, query, timeout, cx).await;
        let targets = assigned_functions(project, query, owner.as_ref(), timeout, cx).await;
        if !targets.is_empty() {
            return TargetsFromIndex {
                targets,
                ..TargetsFromIndex::default()
            };
        }
        definitions = match &owner {
            Some(owner) => method_definitions(project, query, &owner.name, timeout, cx).await,
            None => index_definitions(project, &query.name, query.near.clone(), timeout, cx).await,
        };
        definitions.retain(|definition| definition.kind == DefinitionKind::Method);
    } else {
        definitions =
            index_definitions(project, &query.name, query.near.clone(), timeout, cx).await;
        query
            .context
            .retain_possible(&mut definitions, query.language);
    }
    definitions.retain(|definition| !definition.is_declaration);
    TargetsFromIndex {
        targets: nearest_first(definitions, query, cx).await,
        ..TargetsFromIndex::default()
    }
}

/// The type that holds the member under the cursor.
struct MemberOwner {
    name: String,
    type_ref: Option<TypeRef>,
}

async fn member_owner(
    project: &WeakEntity<Project>,
    query: &IndexQuery,
    timeout: Duration,
    cx: &mut AsyncApp,
) -> Option<MemberOwner> {
    if let Some(described) = describe_member(project, query, timeout, cx).await {
        let type_ref = described.owner?;
        return Some(MemberOwner {
            name: type_ref.name.clone(),
            type_ref: Some(type_ref),
        });
    }
    let is_declared_here = query.origin.buffer.read_with(cx, |buffer, _| {
        let snapshot = buffer.snapshot();
        is_name_of_member_declaration(&snapshot, query.origin.range.to_offset(&snapshot))
    });
    if !is_declared_here {
        return None;
    }
    let name = enclosing_scope_name(&query.origin, timeout, cx).await?;
    Some(MemberOwner {
        name,
        type_ref: None,
    })
}

fn is_name_of_member_declaration(snapshot: &BufferSnapshot, range: Range<usize>) -> bool {
    snapshot
        .syntax_layers_for_range(range.clone(), false)
        .any(|layer| {
            let mut node = layer
                .node()
                .descendant_for_byte_range(range.start, range.end);
            while let Some(parent) = node.and_then(|node| node.parent()) {
                if parent.kind() == "field_declaration" {
                    return true;
                }
                if !parent.kind().ends_with("_declarator") {
                    return false;
                }
                node = Some(parent);
            }
            false
        })
}

/// The functions stored into the member under the cursor (`.open = foo_open`), by the closest
/// place that does so. Those known to be stored into another type's member are left out.
async fn assigned_functions(
    project: &WeakEntity<Project>,
    query: &IndexQuery,
    owner: Option<&MemberOwner>,
    timeout: Duration,
    cx: &mut AsyncApp,
) -> Vec<IndexTarget> {
    let mut assignments = index_assignments(project, &query.name, false, timeout, cx).await;
    if let Some(owner) = owner {
        let unrelated =
            unrelated_containers(project, query, owner, &assignments, timeout, cx).await;
        assignments.retain(|assignment| {
            assignment
                .container
                .as_ref()
                .is_none_or(|container| !unrelated.contains(container))
        });
    }
    if let Some(near) = query.near.clone() {
        let snapshot = query
            .origin
            .buffer
            .read_with(cx, |buffer, _| buffer.snapshot());
        assignments = cx
            .background_executor()
            .spawn(async move {
                sort_by_distance(&mut assignments, &near, &snapshot.text(), |assignment| {
                    &assignment.path
                });
                assignments
            })
            .await;
    }
    let mut seen = HashSet::default();
    let functions = assignments
        .into_iter()
        .map(|assignment| (assignment.function, assignment.path))
        .filter(|function| seen.insert(function.clone()))
        .take(MAX_ASSIGNED_FUNCTIONS)
        .collect::<Vec<_>>();
    let mut seen = HashSet::default();
    futures::stream::iter(functions)
        .map(|(function, path)| {
            let mut cx = cx.clone();
            async move {
                // Such functions are usually `static`, and so only known by the file that
                // stores them.
                let mut definitions =
                    index_definitions(project, &function, Some(path.clone()), timeout, &mut cx)
                        .await;
                definitions.retain(|definition| is_function_kind(definition.kind));
                retain_own_static(&mut definitions, Some(&path));
                if definitions
                    .iter()
                    .any(|definition| !definition.is_declaration)
                {
                    definitions.retain(|definition| !definition.is_declaration);
                } else {
                    definitions.truncate(1);
                }
                definitions
            }
        })
        .buffered(MAX_CONCURRENT_OPENS)
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .flatten()
        .map(IndexTarget::from)
        .filter(|target| seen.insert(target.clone()))
        .collect()
}

fn is_function_kind(kind: DefinitionKind) -> bool {
    matches!(
        kind,
        DefinitionKind::Function | DefinitionKind::Method | DefinitionKind::FunctionMacro
    )
}

/// Which of the types that `assignments` name are not `owner`, under this name or as a typedef
/// of it. A type that the index cannot tell is not among them.
async fn unrelated_containers(
    project: &WeakEntity<Project>,
    query: &IndexQuery,
    owner: &MemberOwner,
    assignments: &[IndexedAssignment],
    timeout: Duration,
    cx: &mut AsyncApp,
) -> HashSet<String> {
    let mut uses = HashMap::<&String, usize>::default();
    for container in assignments
        .iter()
        .filter_map(|assignment| assignment.container.as_ref())
        .filter(|container| **container != owner.name)
    {
        *uses.entry(container).or_default() += 1;
    }
    let mut containers = uses.into_iter().collect::<Vec<_>>();
    containers.sort_by(|(left_name, left_uses), (right_name, right_uses)| {
        right_uses
            .cmp(left_uses)
            .then_with(|| left_name.cmp(right_name))
    });
    futures::stream::iter(
        containers
            .into_iter()
            .take(MAX_RESOLVED_CONTAINERS)
            .map(|(container, _)| container.clone()),
    )
    .map(|container| {
        let mut cx = cx.clone();
        async move {
            let request = project
                .update(&mut cx, |project, cx| {
                    project.symbol_index_store().update(cx, |store, cx| {
                        store.resolve_type(&container, None, query.near.clone(), 1, cx)
                    })
                })
                .ok()?;
            let resolved = within(timeout, request, &mut cx).await;
            let mut types = resolved
                .types
                .iter()
                .filter_map(|summary| summary.type_ref.as_ref())
                .peekable();
            types.peek()?;
            let is_owner = types.any(|type_ref| match &owner.type_ref {
                Some(owner) => {
                    type_ref.name == owner.name
                        || (type_ref.path == owner.path && type_ref.position == owner.position)
                }
                None => type_ref.name == owner.name,
            });
            (!is_owner).then_some(container)
        }
    })
    .buffer_unordered(MAX_CONCURRENT_OPENS)
    .filter_map(async |container| container)
    .collect()
    .await
}

async fn index_assignments(
    project: &WeakEntity<Project>,
    name: &str,
    by_function: bool,
    timeout: Duration,
    cx: &mut AsyncApp,
) -> Vec<IndexedAssignment> {
    let Ok(assignments) = project.update(cx, |project, cx| {
        project
            .symbol_index_store()
            .update(cx, |store, cx| store.assignments(name, by_function, cx))
    }) else {
        return Vec::new();
    };
    within(timeout, assignments, cx).await
}

/// Where the function under the cursor is defined, declared, called and stored into a member, by
/// its name. `None` for anything but a function: the index does not hold where variables and
/// types are used.
pub async fn references_by_name(
    project: &WeakEntity<Project>,
    query: &IndexQuery,
    cx: &mut AsyncApp,
) -> Option<LocationsAnswer> {
    if matches!(query.context, NameContext::Tag(_) | NameContext::Type)
        || cx.update(|cx| query.local_target(cx)).is_some()
    {
        return None;
    }
    let timeout = cx.update(|cx| query.language_server_timeout(cx));
    let mut definitions =
        index_definitions(project, &query.name, query.near.clone(), timeout, cx).await;
    query
        .context
        .retain_possible(&mut definitions, query.language);
    retain_own_static(&mut definitions, query.near.as_ref());
    if !can_mean_function(&definitions, query, cx) {
        return None;
    }
    definitions.retain(|definition| is_function_kind(definition.kind));
    let mut sites = function_uses(project, query, &definitions, timeout, cx).await;
    let origin = query.origin.buffer.read_with(cx, |buffer, _| {
        query.origin.range.start.to_point(buffer)..query.origin.range.end.to_point(buffer)
    });
    let is_at_origin = |path: &ProjectPath, name_range: &Range<Point>| {
        Some(path) == query.near.as_ref() && overlaps(name_range, &origin)
    };
    if definitions.iter().any(|definition| {
        !definition.is_declaration && is_at_origin(&definition.path, &definition.name_range)
    }) {
        // Another function of the name is not a use of this one.
        definitions.retain(|definition| {
            definition.is_declaration || is_at_origin(&definition.path, &definition.name_range)
        });
    }
    sites.extend(definitions.into_iter().map(IndexTarget::from));
    if sites
        .iter()
        .all(|site| is_at_origin(&site.path, &site.name_range))
    {
        return None;
    }
    Some(open_references(project, query, sites, cx).await)
}

/// Whether the name under the cursor is a function's, given what the index knows by that name.
fn can_mean_function(
    definitions: &[IndexedDefinition],
    query: &IndexQuery,
    cx: &mut AsyncApp,
) -> bool {
    let has_functions = definitions
        .iter()
        .any(|definition| is_function_kind(definition.kind));
    match query.context {
        // One that is only called here may be a library's.
        NameContext::Call => has_functions || definitions.is_empty(),
        NameContext::Member => definitions
            .iter()
            .any(|definition| definition.kind == DefinitionKind::Method),
        NameContext::Other => {
            let origin = query.origin.buffer.read_with(cx, |buffer, _| {
                query.origin.range.start.to_point(buffer)..query.origin.range.end.to_point(buffer)
            });
            has_functions
                && (definitions
                    .iter()
                    .all(|definition| is_function_kind(definition.kind))
                    || definitions.iter().any(|definition| {
                        is_function_kind(definition.kind)
                            && Some(&definition.path) == query.near.as_ref()
                            && overlaps(&definition.name_range, &origin)
                    }))
        }
        NameContext::Tag(_) | NameContext::Type => false,
    }
}

/// Where the function `query` names, one of `definitions`, is called and stored into a member.
async fn function_uses(
    project: &WeakEntity<Project>,
    query: &IndexQuery,
    definitions: &[IndexedDefinition],
    timeout: Duration,
    cx: &mut AsyncApp,
) -> Vec<IndexTarget> {
    let is_method = definitions
        .iter()
        .any(|definition| definition.kind == DefinitionKind::Method);
    // Only its own file can use a `static` function, unless that is a header.
    let is_private = definitions.iter().any(|definition| {
        definition.is_static
            && Some(&definition.path) == query.near.as_ref()
            && !is_header(&definition.path)
    });
    let Ok(callers) = project.update(cx, |project, cx| {
        project.symbol_index_store().update(cx, |store, cx| {
            store.callers(&query.name, MAX_CALLERS_LIMIT, cx)
        })
    }) else {
        return Vec::new();
    };
    let callers = within(timeout, callers, cx).await;
    let assignments = index_assignments(project, &query.name, true, timeout, cx).await;
    // Without a place to be near, the index gives every file's `static` functions. The uses in
    // those files are of their own.
    let hidden_in = index_definitions(project, &query.name, None, timeout, cx)
        .await
        .into_iter()
        .filter(|definition| {
            definition.is_static
                && is_function_kind(definition.kind)
                && !is_header(&definition.path)
                && Some(&definition.path) != query.near.as_ref()
        })
        .map(|definition| definition.path)
        .collect::<HashSet<_>>();
    let calls = callers
        .calls
        .into_iter()
        .filter(|call| call.callee == query.name && (call.kind != CallKind::Member || is_method))
        .map(|call| (call.path, call.range));
    let stores = assignments
        .into_iter()
        .map(|assignment| (assignment.path, assignment.range));
    calls
        .chain(stores)
        .filter(|(path, _)| {
            if is_private {
                Some(path) == query.near.as_ref()
            } else {
                !hidden_in.contains(path)
            }
        })
        .map(|(path, name_range)| IndexTarget { path, name_range })
        .collect()
}

fn is_header(path: &ProjectPath) -> bool {
    crate::symbol_index_store::is_header_path(path.path.as_unix_str())
}

async fn open_references(
    project: &WeakEntity<Project>,
    query: &IndexQuery,
    sites: Vec<IndexTarget>,
    cx: &mut AsyncApp,
) -> LocationsAnswer {
    let near = query.near.clone();
    let snapshot = query
        .origin
        .buffer
        .read_with(cx, |buffer, _| buffer.snapshot());
    let mut files = cx
        .background_executor()
        .spawn(async move {
            let mut files = HashMap::<ProjectPath, HashSet<Range<Point>>>::default();
            for site in sites {
                files.entry(site.path).or_default().insert(site.name_range);
            }
            let mut files = files.into_iter().collect::<Vec<_>>();
            files.sort_by(|(left, _), (right, _)| left.cmp(right));
            if let Some(near) = near {
                sort_by_distance(&mut files, &near, &snapshot.text(), |(path, _)| path);
            }
            files
        })
        .await;
    let omitted = files
        .split_off(files.len().min(MAX_REFERENCE_FILES))
        .iter()
        .map(|(_, ranges)| ranges.len())
        .sum();
    let targets = files
        .into_iter()
        .flat_map(|(path, ranges)| {
            ranges.into_iter().map(move |name_range| IndexTarget {
                path: path.clone(),
                name_range,
            })
        })
        .collect();
    LocationsAnswer {
        locations: open_index_targets(project, targets, cx)
            .await
            .into_iter()
            .map(|(location, _)| location)
            .collect(),
        omitted,
    }
}

/// Where the definitions in a [`CompletedDefinitions`] are from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DefinitionsSource {
    LanguageServer,
    /// The language server found the declaration, and the index the definition of it.
    IndexFromDeclaration,
    /// The language server had no answer, and the function around the name declares it.
    Local,
    /// The language server had no answer. The index goes by the name alone, so these can be
    /// other things of the same name.
    NameMatch,
}

pub struct CompletedDefinitions {
    pub links: Vec<LocationLink>,
    /// The language server's answer, for [`DefinitionsSource::IndexFromDeclaration`].
    pub declarations: Vec<LocationLink>,
    pub source: DefinitionsSource,
}

impl CompletedDefinitions {
    /// Goes back to the language server's answer when nothing is left of the index's.
    pub fn or_declarations(mut self) -> Self {
        if self.links.is_empty() && !self.declarations.is_empty() {
            self.links = std::mem::take(&mut self.declarations);
            self.source = DefinitionsSource::LanguageServer;
        }
        self
    }
}

/// `Project::definitions`, completed from the symbol index in C and C++ like "go to definition"
/// in the editor. Waits longer for the language server than a person would.
pub fn definitions_completed_by_index(
    project: &Entity<Project>,
    buffer: &Entity<Buffer>,
    position: text::Anchor,
    cx: &mut App,
) -> Task<Result<CompletedDefinitions>> {
    let from_language_server =
        project.update(cx, |project, cx| project.definitions(buffer, position, cx));
    let query = index_query(buffer, position, cx);
    let project = project.downgrade();
    cx.spawn(async move |cx| {
        let from_server = |links: Option<Vec<LocationLink>>| CompletedDefinitions {
            links: links.unwrap_or_default(),
            declarations: Vec::new(),
            source: DefinitionsSource::LanguageServer,
        };
        let Some(query) = query else {
            return Ok(from_server(from_language_server.await?));
        };
        let timeout = cx.update(|cx| query.language_server_timeout(cx));
        let definitions = project.update(cx, |project, cx| {
            query.request_definitions(project, timeout, cx)
        })?;
        let patience = cx.background_executor().timer(LANGUAGE_SERVER_PATIENCE);
        let mut from_language_server = from_language_server.fuse();
        let answered = futures::select_biased! {
            answer = from_language_server => Some(answer),
            _ = patience.fuse() => None,
        };
        if let Some(Ok(Some(links))) = &answered
            && !links.is_empty()
            && !cx.update(|cx| {
                query.is_implicit_declaration(links.iter().map(|link| &link.target), cx)
            })
        {
            let targets =
                definitions_of_declarations(&project, &query, links, definitions, timeout, cx)
                    .await;
            let completed = open_definitions(&project, &query, targets, cx).await;
            if !completed.is_empty() {
                return Ok(CompletedDefinitions {
                    links: completed,
                    declarations: links.clone(),
                    source: DefinitionsSource::IndexFromDeclaration,
                });
            }
        } else {
            let found = targets_from_index(&project, &query, definitions, timeout, cx).await;
            let links = open_definitions(&project, &query, found.targets, cx).await;
            if !links.is_empty() {
                return Ok(CompletedDefinitions {
                    links,
                    declarations: Vec::new(),
                    source: if found.is_local {
                        DefinitionsSource::Local
                    } else {
                        DefinitionsSource::NameMatch
                    },
                });
            }
        }
        let answer = match answered {
            Some(answer) => answer,
            None => from_language_server.await,
        };
        Ok(from_server(answer?))
    })
}

async fn open_definitions(
    project: &WeakEntity<Project>,
    query: &IndexQuery,
    mut targets: Vec<IndexTarget>,
    cx: &mut AsyncApp,
) -> Vec<LocationLink> {
    targets.truncate(MAX_CANDIDATES);
    open_index_targets(project, targets, cx)
        .await
        .into_iter()
        .map(|(target, _)| LocationLink {
            origin: Some(query.origin.clone()),
            target,
        })
        .collect()
}

/// What could be opened of `targets`, in the same order, each with its range as a [`Point`]
/// range.
pub async fn open_index_targets(
    project: &WeakEntity<Project>,
    targets: Vec<IndexTarget>,
    cx: &mut AsyncApp,
) -> Vec<(Location, Range<Point>)> {
    let opened = futures::stream::iter(targets)
        .map(|target| {
            let open = project.update(cx, |project, cx| {
                project.open_buffer(target.path.clone(), cx)
            });
            async move { anyhow::Ok((open?.await?, target.name_range)) }
        })
        .buffered(MAX_CONCURRENT_OPENS)
        .collect::<Vec<_>>()
        .await;
    opened
        .into_iter()
        .filter_map(|opened| opened.log_err())
        .map(|(buffer, name_range)| {
            let (range, point_range) = buffer.read_with(cx, |buffer, _| {
                let start = buffer.clip_point(name_range.start, Bias::Left);
                let end = buffer.clip_point(name_range.end, Bias::Left);
                (
                    buffer.anchor_after(start)..buffer.anchor_before(end),
                    start..end,
                )
            });
            (Location { buffer, range }, point_range)
        })
        .collect()
}

async fn index_definitions(
    project: &WeakEntity<Project>,
    name: &str,
    near: Option<ProjectPath>,
    timeout: Duration,
    cx: &mut AsyncApp,
) -> Vec<IndexedDefinition> {
    let Ok(definitions) = project.update(cx, |project, cx| {
        project
            .symbol_index_store()
            .update(cx, |store, cx| store.definitions(name, near, cx))
    }) else {
        return Vec::new();
    };
    within(timeout, definitions, cx).await
}

/// A remote index that never answers must not hold the jump up for long.
async fn within<T: Default + 'static>(
    timeout: Duration,
    answer: Task<Result<T>>,
    cx: &mut AsyncApp,
) -> T {
    let timer = cx.background_executor().timer(timeout);
    futures::select_biased! {
        answer = answer.fuse() => answer.log_err().unwrap_or_default(),
        _ = timer.fuse() => T::default(),
    }
}

/// What the text around a name says it could be a declaration of. Only the index can tell a
/// prototype or an `extern` variable from, say, a local variable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeclarationShape {
    /// `struct name;` or `struct name *`, which the index does not hold.
    Tag(&'static [DefinitionKind]),
    /// `name(...);`
    Function,
    /// `name;`
    Other,
}

struct DeclarationTarget {
    location: Location,
    path: ProjectPath,
    name_range: Range<Point>,
    shape: DeclarationShape,
}

/// The definitions the index knows of what `links` only declare. Empty when the language
/// server's answer is to be kept.
pub async fn definitions_of_declarations(
    project: &WeakEntity<Project>,
    query: &IndexQuery,
    links: &[LocationLink],
    definitions: SharedDefinitions,
    timeout: Duration,
    cx: &mut AsyncApp,
) -> Vec<IndexTarget> {
    let definitions =
        indexed_definitions_of_declarations(project, query, links, definitions, timeout, cx).await;
    nearest_first(definitions, query, cx).await
}

async fn indexed_definitions_of_declarations(
    project: &WeakEntity<Project>,
    query: &IndexQuery,
    links: &[LocationLink],
    definitions: SharedDefinitions,
    timeout: Duration,
    cx: &mut AsyncApp,
) -> Vec<IndexedDefinition> {
    // Decided from the text first, so that a language server's proper answer
    // does not wait for the index, which can be on a remote host.
    let targets = project.update(cx, |project, cx| {
        let origin = query.origin.buffer.read(cx).snapshot();
        // From a definition, language servers go back to the declaration.
        if is_name_of_definition(&origin, query.origin.range.to_offset(&origin)) {
            return None;
        }
        links
            .iter()
            .map(|link| declaration_target(project, link, &query.name, cx))
            .collect::<Option<Vec<_>>>()
    });
    let Ok(Some(targets)) = targets else {
        return Vec::new();
    };
    let Some(first) = targets.first() else {
        return Vec::new();
    };

    let mut found = definitions.await;
    let origin_range = query.origin.buffer.read_with(cx, |buffer, _| {
        query.origin.range.start.to_point(buffer)..query.origin.range.end.to_point(buffer)
    });
    let at_a_definition = found.iter().any(|definition| {
        !definition.is_declaration
            && Some(&definition.path) == query.near.as_ref()
            && overlaps(&definition.name_range, &origin_range)
    });
    if at_a_definition {
        return Vec::new();
    }

    let mut declaration = None;
    for target in &targets {
        if matches!(target.shape, DeclarationShape::Tag(_)) {
            continue;
        }
        let in_target_file = || {
            found
                .iter()
                .filter(|definition| definition.path == target.path)
        };
        let indexed = match in_target_file()
            .find(|definition| overlaps(&definition.name_range, &target.name_range))
        {
            Some(definition) if !definition.is_declaration => return Vec::new(),
            Some(definition) => Some(definition),
            // The index reads the file on disk, so unsaved edits move the prototype.
            None if target.shape == DeclarationShape::Function => {
                in_target_file().find(|definition| definition.is_declaration)
            }
            None => None,
        };
        let known = match indexed {
            Some(definition) => Declaration {
                path: definition.path.clone(),
                is_function: definition.kind != DefinitionKind::Variable,
                is_static: definition.is_static,
            },
            // The index reads a `.h` file as C unless it has a namespace or a template, and
            // so misses the members of its classes. It also misses prototypes with macros it
            // cannot expand (`API_EXPORT int foo(void) API_DEPRECATED;`).
            None if target.shape == DeclarationShape::Function
                && (enclosing_scope_name(&target.location, timeout, cx)
                    .await
                    .is_some()
                    || is_prototype_with_external_linkage(&target.location, cx)) =>
            {
                Declaration {
                    path: target.path.clone(),
                    is_function: true,
                    is_static: false,
                }
            }
            None => return Vec::new(),
        };
        declaration.get_or_insert(known);
    }

    if let DeclarationShape::Tag(kinds) = first.shape {
        found.retain(|definition| !definition.is_declaration && kinds.contains(&definition.kind));
    } else if let Some(declaration) = declaration {
        found.retain(|definition| declaration.is_defined_by(definition));
        if found
            .iter()
            .any(|definition| definition.language == SourceLanguage::Cpp)
        {
            // The same member name is common in unrelated classes.
            if let Some(scope) = enclosing_scope_name(&first.location, timeout, cx).await {
                let name = format!("{scope}::{}", query.name);
                found = index_definitions(project, &name, query.near.clone(), timeout, cx).await;
                found.retain(|definition| declaration.is_defined_by(definition));
            } else {
                found.retain(|definition| definition.kind != DefinitionKind::Method);
            }
        }
    }
    narrow_by_path(found, &targets)
}

struct Declaration {
    path: ProjectPath,
    is_function: bool,
    is_static: bool,
}

impl Declaration {
    fn is_defined_by(&self, definition: &IndexedDefinition) -> bool {
        let same_kind = match definition.kind {
            DefinitionKind::Function | DefinitionKind::Method => self.is_function,
            DefinitionKind::Variable => !self.is_function,
            _ => false,
        };
        // A definition may leave out the `static` of its declaration, but then both are in
        // one file.
        let same_linkage = definition.is_static == self.is_static
            || (self.is_static && definition.path == self.path);
        !definition.is_declaration && same_kind && same_linkage
    }
}

fn overlaps(left: &Range<Point>, right: &Range<Point>) -> bool {
    left.start < right.end && right.start < left.end
}

fn declaration_target(
    project: &Project,
    link: &LocationLink,
    name: &str,
    cx: &App,
) -> Option<DeclarationTarget> {
    let buffer = link.target.buffer.read(cx);
    let file = buffer.file()?;
    let path = ProjectPath {
        worktree_id: file.worktree_id(cx),
        path: file.path().clone(),
    };
    // A library's header: the project's namesakes are other things.
    if !project
        .worktree_for_id(path.worktree_id, cx)?
        .read(cx)
        .is_visible()
    {
        return None;
    }
    let snapshot = buffer.snapshot();
    let (range, _) = snapshot.surrounding_word(link.target.range.start, None);
    if snapshot.text_for_range(range.clone()).collect::<String>() != name {
        return None;
    }
    Some(DeclarationTarget {
        location: link.target.clone(),
        path,
        shape: declaration_shape(&snapshot, range.clone())?,
        name_range: range.to_point(&snapshot),
    })
}

/// `None` when the text shows a body, an initializer, a parameter or an enumerator.
fn declaration_shape(snapshot: &BufferSnapshot, name: Range<usize>) -> Option<DeclarationShape> {
    let keyword = snapshot
        .reversed_chars_at(name.start)
        .skip_while(|character| character.is_whitespace())
        .take_while(|character| character.is_alphanumeric() || *character == '_')
        .take("struct".len() + 1)
        .collect::<Vec<_>>();
    let tag_kinds = tag_kinds(&keyword.into_iter().rev().collect::<String>());

    let mut characters = snapshot
        .chars_at(name.end)
        .take(MAX_DECLARATION_LENGTH)
        .peekable();
    let mut depth = 0usize;
    let mut first = None;
    while let Some(character) = characters.next() {
        if character.is_whitespace() {
            continue;
        }
        if character == '/' {
            match characters.peek() {
                Some('/') => {
                    characters.find(|character| *character == '\n');
                    continue;
                }
                Some('*') => {
                    characters.next();
                    let mut previous = ' ';
                    characters.find(|character| {
                        let ends = previous == '*' && *character == '/';
                        previous = *character;
                        ends
                    });
                    continue;
                }
                _ => {}
            }
        }
        let first = *first.get_or_insert(character);
        if let Some(kinds) = tag_kinds {
            // Not `>` or `=`, and `,` only in C's way: `template <class name>` declares a
            // parameter.
            let is_declaration = match first {
                ';' | '*' | '&' => true,
                ',' | ')' => !kinds.contains(&DefinitionKind::Enum) || kinds.len() == 1,
                _ => false,
            };
            return is_declaration.then_some(DeclarationShape::Tag(kinds));
        }
        match character {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.checked_sub(1)?,
            '{' | '}' | '=' if depth == 0 => return None,
            ';' if depth == 0 => {
                return Some(if first == '(' {
                    DeclarationShape::Function
                } else {
                    DeclarationShape::Other
                });
            }
            _ => {}
        }
    }
    None
}

/// Whether `range` is the name in a definition, as opposed to a use or a declaration of it.
fn is_name_of_definition(snapshot: &BufferSnapshot, range: Range<usize>) -> bool {
    snapshot
        .syntax_layers_for_range(range.clone(), false)
        .any(|layer| {
            let Some(mut node) = layer
                .node()
                .descendant_for_byte_range(range.start, range.end)
            else {
                return false;
            };
            let mut is_function = false;
            while let Some(parent) = node.parent() {
                let is_field = |field: &str| {
                    parent
                        .child_by_field_name(field)
                        .is_some_and(|child| child.id() == node.id())
                };
                match parent.kind() {
                    "function_definition" | "init_declarator" => return is_field("declarator"),
                    "declaration" => {
                        return !is_field("type") && !is_function && !is_extern(parent, snapshot);
                    }
                    "struct_specifier" | "union_specifier" | "enum_specifier"
                    | "class_specifier" => {
                        return is_field("name") && parent.child_by_field_name("body").is_some();
                    }
                    "function_declarator" if is_field("declarator") => is_function = true,
                    "array_declarator" if is_field("declarator") => {}
                    "qualified_identifier" if is_field("name") => {}
                    "pointer_declarator"
                    | "reference_declarator"
                    | "parenthesized_declarator"
                    | "attributed_declarator" => {}
                    _ => return false,
                }
                node = parent;
            }
            false
        })
}

/// Whether `name(...);` at `location` declares a function that another file can define, rather
/// than a variable in a function's body.
fn is_prototype_with_external_linkage(location: &Location, cx: &mut AsyncApp) -> bool {
    location.buffer.read_with(cx, |buffer, _| {
        let snapshot = buffer.snapshot();
        let (range, _) = snapshot.surrounding_word(location.range.start, None);
        let is_in_function = snapshot
            .syntax_layers_for_range(range.clone(), false)
            .any(|layer| {
                let mut node = layer
                    .node()
                    .descendant_for_byte_range(range.start, range.end);
                while let Some(current) = node {
                    if current.kind() == "function_definition" {
                        return true;
                    }
                    node = current.parent();
                }
                false
            });
        let specifiers = snapshot
            .reversed_chars_at(range.start)
            .take(MAX_DECLARATION_LENGTH)
            .take_while(|character| !matches!(character, ';' | '{' | '}' | '/'))
            .collect::<Vec<_>>();
        let specifiers = specifiers.into_iter().rev().collect::<String>();
        !is_in_function
            && !specifiers
                .split(|character: char| !character.is_alphanumeric() && character != '_')
                .any(|word| word == "static")
    })
}

/// The innermost named class or namespace around `location`, which the index qualifies names
/// with.
async fn enclosing_scope_name(
    location: &Location,
    timeout: Duration,
    cx: &mut AsyncApp,
) -> Option<String> {
    let parsed = location
        .buffer
        .read_with(cx, |buffer, _| buffer.parsing_idle());
    let timer = cx.background_executor().timer(timeout);
    futures::select_biased! {
        _ = parsed.fuse() => {}
        _ = timer.fuse() => {}
    }
    location.buffer.read_with(cx, |buffer, _| {
        let snapshot = buffer.snapshot();
        let range = location.range.to_offset(&snapshot);
        snapshot
            .syntax_layers_for_range(range.clone(), false)
            .find_map(|layer| {
                let mut node = layer
                    .node()
                    .descendant_for_byte_range(range.start, range.end)?;
                while let Some(parent) = node.parent() {
                    node = parent;
                    if node.kind() == "function_definition" {
                        // `name(...);` in a body is a variable.
                        return None;
                    }
                    if !matches!(
                        node.kind(),
                        "class_specifier" | "struct_specifier" | "namespace_definition"
                    ) {
                        continue;
                    }
                    let typedef = || {
                        node.parent()
                            .filter(|parent| parent.kind() == "type_definition")?
                            .child_by_field_name("declarator")
                            .filter(|declarator| declarator.kind() == "type_identifier")
                    };
                    let Some(mut name) = node.child_by_field_name("name").or_else(typedef) else {
                        continue;
                    };
                    if name.kind() == "template_type" {
                        name = name.child_by_field_name("name")?;
                    }
                    let name = snapshot
                        .text_for_range(name.byte_range())
                        .collect::<String>();
                    return name.rsplit("::").next().map(|name| name.trim().to_string());
                }
                None
            })
    })
}

/// Of several definitions, prefers `foo.c` next to the declaring `foo.h`, then those that are
/// either next to it or named like it. The folder and the file name can disagree
/// (`include/foo.h` with `src/foo.c` and `include/other.c`), and neither wins alone.
fn narrow_by_path(
    definitions: Vec<IndexedDefinition>,
    declarations: &[DeclarationTarget],
) -> Vec<IndexedDefinition> {
    let is_near = |definition: &IndexedDefinition| {
        let path = &definition.path;
        declarations
            .iter()
            .map(|declaration| {
                let same_folder = path.worktree_id == declaration.path.worktree_id
                    && path.path.parent() == declaration.path.path.parent();
                let same_name = path.path.file_stem() == declaration.path.path.file_stem();
                usize::from(same_folder) + usize::from(same_name)
            })
            .max()
            .unwrap_or(0)
    };
    let nearest = definitions.iter().map(is_near).max().unwrap_or(0);
    definitions
        .into_iter()
        .filter(|definition| is_near(definition) == nearest)
        .collect()
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    #[gpui::test]
    async fn test_declaration_shapes(cx: &mut TestAppContext) {
        use super::{DeclarationShape, declaration_shape};
        use gpui::AppContext as _;

        // The name is the last `foo` before `|`.
        for (text, expected) in [
            ("int foo|(void);", Some("function")),
            (
                "int foo|(int a, /* ) { */ int b // 1) {\n) __attribute__((x));",
                Some("function"),
            ),
            ("extern int foo|;", Some("other")),
            ("struct foo|;", Some("tag")),
            ("void f(struct foo| *a);", Some("tag")),
            ("mystruct foo|;", Some("other")),
            ("struct foo| {", None),
            ("struct foo| : base {", None),
            ("template <class foo|> void f();", None),
            ("template <class foo|, int n> void f();", None),
            ("int foo|(void) {", None),
            ("int foo| = 1;", None),
            ("int f(int foo|) { return 1; }", None),
            ("enum { foo| };", None),
        ] {
            let end = text.find('|').expect("a marker");
            let buffer = cx.new(|cx| language::Buffer::local(text.replace('|', ""), cx));
            let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
            let shape = declaration_shape(&snapshot, end - 3..end).map(|shape| match shape {
                DeclarationShape::Tag(_) => "tag",
                DeclarationShape::Function => "function",
                DeclarationShape::Other => "other",
            });
            assert_eq!(shape, expected, "{text}");
        }
    }
}
