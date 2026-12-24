//! ADR-F68: "go to definition" in C and C++ falls back on the project's
//! name-based symbol index when the language server has no answer (none
//! running, an empty answer, or no answer in time), which is common in large
//! C projects without a complete `compile_commands.json`.
//!
//! ADR-F109: such a language server often does answer, but only with the
//! prototype in the header. The index then supplies the definition.

use std::{ops::Range, time::Duration};

use anyhow::Result;
use futures::{FutureExt as _, StreamExt as _, future::Shared};
use gpui::{App, AsyncApp, Context, Entity, EntityId, Global, Task, WeakEntity};
use language::{
    Bias, Buffer, BufferSnapshot, CharKind, Node, OffsetRangeExt as _, Point, ToOffset as _,
    ToPoint as _,
};
use project::{
    Location, LocationLink, Project, ProjectPath,
    project_settings::ProjectSettings,
    symbol_index_store::{
        ChainRootOrigin, DefinitionKind, IndexedDefinition, MemberSummaryKind, SourceLanguage,
        SymbolIndexStatus, TypeHoverSubject, sort_definitions_by_distance,
    },
};
use settings::Settings as _;
use util::ResultExt as _;
use workspace::{Toast, Workspace, notifications::NotificationId};

use crate::hover_links::HoverLink;

/// More candidates than this are not opened; a name this common is better
/// searched for.
const MAX_CANDIDATES: usize = 64;

/// On a remote host, each candidate's file is a round trip.
const MAX_CONCURRENT_OPENS: usize = 8;

/// How long the language server has before the index may answer instead, when the index's answer
/// is all but certain. A busy clangd (still indexing a large project) would otherwise hold up
/// every jump until `symbol_index.language_server_timeout_ms`.
const LANGUAGE_SERVER_HEAD_START: Duration = Duration::from_millis(400);

/// How far past a name to look for the end of its declaration.
const MAX_DECLARATION_LENGTH: usize = 4096;

/// Why the index was asked instead of using the language server's answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum NameMatchReason {
    #[default]
    NoAnswer,
    OnlyDeclarations,
}

/// What the caller does with the definitions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DefinitionsUse {
    Jump,
    /// Only whether there are any matters, until [`remaining_name_matches`] is asked for.
    Underline,
}

/// The targets of the most recent answer that came from the index, so that
/// the list they are shown in can say they are name matches.
#[derive(Default)]
struct NameMatchTargets {
    /// The closest to the cursor first.
    targets: Vec<(EntityId, Range<Point>)>,
    reason: NameMatchReason,
    /// The targets after those, when only the first was opened.
    unopened: Option<UnopenedTargets>,
}

struct UnopenedTargets {
    origin: Location,
    targets: Vec<IndexTarget>,
}

/// Places that are all from the index's most recent answer.
pub(crate) struct NameMatch {
    pub(crate) reason: NameMatchReason,
    /// The one of them closest to the cursor.
    pub(crate) nearest: (EntityId, Range<Point>),
}

impl Global for NameMatchTargets {}

struct IndexQuery {
    name: String,
    near: Option<ProjectPath>,
    origin: Location,
    position: text::Anchor,
    language: SourceLanguage,
    context: NameContext,
}

/// What the syntax around a name says it can be. The index knows names only, and in C one name
/// can be a function, a type and a member at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NameContext {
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
#[derive(Clone, Debug, PartialEq, Eq)]
struct IndexTarget {
    path: ProjectPath,
    name_range: Range<Point>,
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
fn index_query(buffer: &Entity<Buffer>, position: text::Anchor, cx: &App) -> Option<IndexQuery> {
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

pub(crate) fn name_context(snapshot: &BufferSnapshot, range: Range<usize>) -> NameContext {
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
    pub(crate) fn retain_possible(
        self,
        definitions: &mut Vec<IndexedDefinition>,
        language: SourceLanguage,
    ) {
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

/// `Project::definitions`, completed from the symbol index in C and C++ when
/// the language server gives nothing, or only declarations of something whose
/// definition the index knows. Any other language server's answer is used as it is.
pub(crate) fn definitions_with_index_fallback(
    project: &mut Project,
    buffer: &Entity<Buffer>,
    position: text::Anchor,
    definitions_use: DefinitionsUse,
    cx: &mut Context<Project>,
) -> Task<Result<Option<Vec<LocationLink>>>> {
    let from_language_server = project.definitions(buffer, position, cx);
    let Some(query) = index_query(buffer, position, cx) else {
        return from_language_server;
    };
    let timeout = query
        .near
        .as_ref()
        .map(|near| {
            ProjectSettings::get(Some(near.into()), cx)
                .symbol_index
                .language_server_timeout
        })
        .unwrap_or_else(|| {
            ProjectSettings::get_global(cx)
                .symbol_index
                .language_server_timeout
        });
    // Asked for at once, so that a wait for the language server is not followed by another for
    // an index on a remote host.
    let definitions = {
        let definitions = project.symbol_index_store().update(cx, |store, cx| {
            store.definitions(&query.name, query.near.clone(), cx)
        });
        cx.spawn(async move |_, cx| within(timeout, definitions, cx).await)
            .shared()
    };
    cx.spawn(async move |project, cx| {
        let mut deadline = cx.background_executor().timer(timeout).fuse();
        let head_start = LANGUAGE_SERVER_HEAD_START.min(timeout);
        let head_start = cx.background_executor().timer(head_start);
        let mut from_language_server = from_language_server.fuse();
        let mut answered = futures::select_biased! {
            answer = from_language_server => Some(answer),
            _ = head_start.fuse() => None,
        };
        let mut found = None;
        if answered.is_none() {
            let mut lookup_cx = cx.clone();
            let lookup = targets_from_index(
                &project,
                &query,
                definitions.clone(),
                timeout,
                &mut lookup_cx,
            )
            .fuse();
            futures::pin_mut!(lookup);
            loop {
                futures::select_biased! {
                    answer = from_language_server => {
                        answered = Some(answer);
                        break;
                    }
                    targets = lookup => {
                        if targets.are_certain {
                            let links = open_targets(
                                &project,
                                &query.origin,
                                targets.targets.clone(),
                                NameMatchReason::NoAnswer,
                                definitions_use,
                                cx,
                            )
                            .await;
                            if !links.is_empty() {
                                return Ok(Some(links));
                            }
                        }
                        found = Some(targets);
                    }
                    _ = deadline => {
                        if found.is_none() {
                            found = Some((&mut lookup).await);
                        }
                        break;
                    }
                }
            }
        }
        match answered {
            Some(Ok(Some(links))) if !links.is_empty() => {
                // clangd without the file's compile flags (no `compile_commands.json`) cannot
                // find a function from a header it cannot resolve, takes the call for an
                // implicit declaration and answers with the name under the cursor itself.
                //
                // A call is the only place where C has an implicit declaration. Elsewhere, an
                // answer with the name itself is right: the name is that of a local variable, a
                // parameter or a field being declared, which the index does not hold, and the
                // index's namesakes are other things.
                let points_back = query.context == NameContext::Call
                    && cx.update(|cx| links.iter().all(|link| points_at(link, &query.origin, cx)));
                if !points_back {
                    let definitions = definitions_of_declarations(
                        &project,
                        &query,
                        &links,
                        definitions.clone(),
                        timeout,
                        cx,
                    )
                    .await;
                    let targets = nearest_first(definitions, &query, cx).await;
                    let from_index = open_targets(
                        &project,
                        &query.origin,
                        targets,
                        NameMatchReason::OnlyDeclarations,
                        definitions_use,
                        cx,
                    )
                    .await;
                    if !from_index.is_empty() {
                        return Ok(Some(from_index));
                    }
                    forget_name_matches(cx);
                    return Ok(Some(links));
                }
                let from_index = links_from_index(
                    &project,
                    &query,
                    found,
                    definitions,
                    timeout,
                    definitions_use,
                    cx,
                )
                .await;
                if from_index.is_empty() {
                    forget_name_matches(cx);
                    Ok(Some(links))
                } else {
                    Ok(Some(from_index))
                }
            }
            Some(answer) => {
                let from_index = links_from_index(
                    &project,
                    &query,
                    found,
                    definitions,
                    timeout,
                    definitions_use,
                    cx,
                )
                .await;
                if from_index.is_empty() {
                    answer
                } else {
                    Ok(Some(from_index))
                }
            }
            None => {
                let from_index = links_from_index(
                    &project,
                    &query,
                    found,
                    definitions,
                    timeout,
                    definitions_use,
                    cx,
                )
                .await;
                if from_index.is_empty() {
                    let answer = from_language_server.await;
                    if matches!(&answer, Ok(Some(links)) if !links.is_empty()) {
                        forget_name_matches(cx);
                    }
                    answer
                } else {
                    Ok(Some(from_index))
                }
            }
        }
    })
}

/// Whether `link` goes to where `origin` already is.
fn points_at(link: &LocationLink, origin: &Location, cx: &App) -> bool {
    if link.target.buffer != origin.buffer {
        return false;
    }
    let snapshot = origin.buffer.read(cx).snapshot();
    let target = link.target.range.to_offset(&snapshot);
    let origin = origin.range.to_offset(&snapshot);
    target.start <= origin.end && origin.start <= target.end
}

fn forget_name_matches(cx: &mut AsyncApp) {
    cx.update(|cx| cx.set_global(NameMatchTargets::default()));
}

async fn links_from_index(
    project: &WeakEntity<Project>,
    query: &IndexQuery,
    found: Option<TargetsFromIndex>,
    definitions: Shared<Task<Vec<IndexedDefinition>>>,
    timeout: Duration,
    definitions_use: DefinitionsUse,
    cx: &mut AsyncApp,
) -> Vec<LocationLink> {
    let found = match found {
        Some(found) => found,
        None => targets_from_index(project, query, definitions, timeout, cx).await,
    };
    open_targets(
        project,
        &query.origin,
        found.targets,
        NameMatchReason::NoAnswer,
        definitions_use,
        cx,
    )
    .await
}

#[derive(Default)]
struct TargetsFromIndex {
    /// The closest to the cursor first.
    targets: Vec<IndexTarget>,
    /// There is one target, and nothing else in the project the name could mean here.
    are_certain: bool,
}

async fn targets_from_index(
    project: &WeakEntity<Project>,
    query: &IndexQuery,
    definitions: Shared<Task<Vec<IndexedDefinition>>>,
    timeout: Duration,
    cx: &mut AsyncApp,
) -> TargetsFromIndex {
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
                        && is_declared_in_function(&snapshot, origin) == Some(false)
                }
                // From a definition, language servers go elsewhere.
                NameContext::Tag(_) | NameContext::Type => {
                    is_type_kind(definition.kind) && !is_name_of_definition(&snapshot, origin)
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

/// The name in `declarator`, unless it is that of a function.
fn declared_object(declarator: Node) -> Option<Node> {
    let mut node = declarator;
    let mut is_function = false;
    loop {
        match node.kind() {
            "identifier" => return (!is_function).then_some(node),
            "function_declarator" => is_function = true,
            "parenthesized_declarator" => {}
            _ => is_function = false,
        }
        node = node
            .child_by_field_name("declarator")
            .or_else(|| node.named_child(0))?;
    }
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

/// Where the member under the cursor is declared, found by following the types of what comes
/// before it (`file->f_op->open`). Empty when one of them is not known.
async fn member_targets(
    project: &WeakEntity<Project>,
    query: &IndexQuery,
    timeout: Duration,
    cx: &mut AsyncApp,
) -> TargetsFromIndex {
    let Some(near) = query.near.clone() else {
        return TargetsFromIndex::default();
    };
    let Ok(described) = project.update(cx, |project, cx| {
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
    }) else {
        return TargetsFromIndex::default();
    };
    let described = within(timeout, described, cx).await;
    let Some(TypeHoverSubject::Member {
        steps,
        complete: true,
        root_origin,
        ..
    }) = described.map(|described| described.subject)
    else {
        return TargetsFromIndex::default();
    };
    let is_only_member = root_origin == Some(ChainRootOrigin::InFile)
        && steps.iter().all(|step| {
            step.owner
                .as_ref()
                .is_none_or(|owner| owner.candidates == 1)
        });
    let Some(step) = steps
        .into_iter()
        .last()
        .filter(|step| step.name == query.name)
    else {
        return TargetsFromIndex::default();
    };
    let Some(member) = step.member else {
        return TargetsFromIndex::default();
    };
    let owner = step.owner;
    if member.kind == MemberSummaryKind::Method
        && let Some(class) = owner.as_ref().and_then(|owner| owner.type_ref.as_ref())
    {
        let name = format!("{}::{}", class.name, query.name);
        let mut definitions =
            index_definitions(project, &name, query.near.clone(), timeout, cx).await;
        definitions.retain(|definition| !definition.is_declaration);
        if !definitions.is_empty() {
            return TargetsFromIndex {
                targets: nearest_first(definitions, query, cx).await,
                are_certain: false,
            };
        }
    }
    let are_certain = is_only_member
        && member.kind != MemberSummaryKind::Method
        && project
            .read_with(cx, |project, cx| is_index_complete(project, query, cx))
            .unwrap_or(false);
    TargetsFromIndex {
        targets: vec![IndexTarget {
            path: owner.and_then(|owner| owner.path).unwrap_or(near),
            name_range: member.range,
        }],
        are_certain,
    }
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

async fn open_targets(
    project: &WeakEntity<Project>,
    origin: &Location,
    mut index_targets: Vec<IndexTarget>,
    reason: NameMatchReason,
    definitions_use: DefinitionsUse,
    cx: &mut AsyncApp,
) -> Vec<LocationLink> {
    index_targets.truncate(MAX_CANDIDATES);
    let mut index_targets = index_targets.into_iter();
    let mut links = Vec::new();
    let mut targets = Vec::new();
    loop {
        let batch = match definitions_use {
            DefinitionsUse::Jump => index_targets.by_ref().collect::<Vec<_>>(),
            DefinitionsUse::Underline => index_targets.by_ref().take(1).collect(),
        };
        if batch.is_empty() {
            break;
        }
        open_links(project, origin, batch, &mut links, &mut targets, cx).await;
        if !links.is_empty() {
            break;
        }
    }
    let unopened = index_targets.collect::<Vec<_>>();
    // A single target left behind cannot label a later list, which has more
    // than one location; a language server's answer forgets it.
    cx.update(|cx| {
        cx.set_global(NameMatchTargets {
            targets,
            reason,
            unopened: (!unopened.is_empty()).then(|| UnopenedTargets {
                origin: origin.clone(),
                targets: unopened,
            }),
        })
    });
    links
}

/// Adds what could be opened of `index_targets` to `links` and `targets`, in the same order.
async fn open_links(
    project: &WeakEntity<Project>,
    origin: &Location,
    index_targets: Vec<IndexTarget>,
    links: &mut Vec<LocationLink>,
    targets: &mut Vec<(EntityId, Range<Point>)>,
    cx: &mut AsyncApp,
) {
    let mut opened = futures::stream::iter(index_targets)
        .map(|target| {
            let open = project.update(cx, |project, cx| {
                project.open_buffer(target.path.clone(), cx)
            });
            async move { anyhow::Ok((open?.await?, target.name_range)) }
        })
        .buffered(MAX_CONCURRENT_OPENS)
        .collect::<Vec<_>>()
        .await;
    for (buffer, name_range) in opened.drain(..).filter_map(|opened| opened.log_err()) {
        let (range, point_range) = buffer.read_with(cx, |buffer, _| {
            let start = buffer.clip_point(name_range.start, Bias::Left);
            let end = buffer.clip_point(name_range.end, Bias::Left);
            (
                buffer.anchor_after(start)..buffer.anchor_before(end),
                start..end,
            )
        });
        targets.push((buffer.entity_id(), point_range));
        links.push(LocationLink {
            origin: Some(origin.clone()),
            target: Location { buffer, range },
        });
    }
}

/// The rest of the index's most recent answer, when `links` has the only one of its targets
/// opened for [`DefinitionsUse::Underline`].
pub(crate) fn remaining_name_matches(
    project: &Entity<Project>,
    links: &[HoverLink],
    cx: &mut App,
) -> Option<Task<Result<Option<Vec<LocationLink>>>>> {
    let (opened, opened_range) = cx.try_global::<NameMatchTargets>()?.targets.first()?;
    links.iter().find(|link| match link {
        HoverLink::Text(link) => {
            let buffer = &link.target.buffer;
            buffer.entity_id() == *opened
                && link.target.range.to_point(buffer.read(cx)) == *opened_range
        }
        _ => false,
    })?;
    let unopened = cx.global_mut::<NameMatchTargets>().unopened.take()?;
    let project = project.downgrade();
    Some(cx.spawn(async move |cx| {
        let mut links = Vec::new();
        let mut targets = Vec::new();
        open_links(
            &project,
            &unopened.origin,
            unopened.targets,
            &mut links,
            &mut targets,
            cx,
        )
        .await;
        cx.update(|cx| {
            if cx.has_global::<NameMatchTargets>() {
                cx.global_mut::<NameMatchTargets>().targets.extend(targets);
            }
        });
        Ok(Some(links))
    }))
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
async fn definitions_of_declarations(
    project: &WeakEntity<Project>,
    query: &IndexQuery,
    links: &[LocationLink],
    definitions: Shared<Task<Vec<IndexedDefinition>>>,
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
            // so misses the members of its classes.
            None if target.shape == DeclarationShape::Function
                && enclosing_scope_name(&target.location, timeout, cx)
                    .await
                    .is_some() =>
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
                        let mut cursor = parent.walk();
                        let is_extern = parent.children(&mut cursor).any(|child| {
                            child.kind() == "storage_class_specifier"
                                && snapshot
                                    .text_for_range(child.byte_range())
                                    .collect::<String>()
                                    == "extern"
                        });
                        return !is_field("type") && !is_function && !is_extern;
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
                    let Some(mut name) = node.child_by_field_name("name") else {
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

struct NameMatchJump;

/// Says that a jump went to the index's only name match: unlike a list, a jump
/// has no title to tell a guess from a language server's answer.
///
/// Not when the language server found the declaration: the index then only had to find its
/// definition, and in a project without compile flags every jump would say so.
pub(crate) fn note_name_match_jump(
    workspace: &Entity<Workspace>,
    reason: NameMatchReason,
    cx: &mut App,
) {
    if reason == NameMatchReason::OnlyDeclarations {
        return;
    }
    let message = i18n::t!("Jumped by name match (no result from the language server)");
    workspace.update(cx, |workspace, cx| {
        workspace.show_toast(
            Toast::new(NotificationId::unique::<NameMatchJump>(), message).autohide(),
            cx,
        );
    });
}

/// When every one of `locations` is a target of the index's most recent
/// answer: why the index was asked, so that their list (or jump) is labelled as
/// name matches, and which of them is the closest. The answer is used up by what it labels.
pub(crate) fn take_name_match<'a>(
    locations: impl IntoIterator<Item = (&'a Entity<Buffer>, &'a Range<Point>)>,
    cx: &mut App,
) -> Option<NameMatch> {
    let matches = cx.try_global::<NameMatchTargets>()?;
    let nearest = locations
        .into_iter()
        .map(|(buffer, range)| {
            matches
                .targets
                .iter()
                .position(|(entity_id, target)| *entity_id == buffer.entity_id() && target == range)
        })
        .collect::<Option<Vec<_>>>()?
        .into_iter()
        .min()?;
    let name_match = NameMatch {
        reason: matches.reason,
        nearest: matches.targets.get(nearest)?.clone(),
    };
    cx.set_global(NameMatchTargets::default());
    Some(name_match)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures::StreamExt as _;
    use gpui::{Modifiers, TestAppContext};
    use language::{Language, LanguageConfig, LanguageMatcher};
    use project::symbol_index_store::{SymbolIndexStatus, build_index_for_tests};
    use workspace::notifications::NotificationId;

    use crate::{
        Editor, GoToDeclaration, GoToDefinition, Navigated, editor_tests::init_test,
        test::editor_lsp_test_context::EditorLspTestContext,
    };

    fn c_language() -> Language {
        Language::new(
            LanguageConfig {
                name: "C".into(),
                matcher: LanguageMatcher {
                    path_suffixes: vec!["c".into()],
                    ..LanguageMatcher::default()
                }
                .into(),
                ..LanguageConfig::default()
            },
            None,
        )
    }

    async fn c_context(cx: &mut TestAppContext) -> EditorLspTestContext {
        c_context_for(c_language(), cx).await
    }

    async fn c_context_for(language: Language, cx: &mut TestAppContext) -> EditorLspTestContext {
        init_test(cx, |_| {});
        EditorLspTestContext::new(
            language,
            lsp::ServerCapabilities {
                definition_provider: Some(lsp::OneOf::Left(true)),
                ..lsp::ServerCapabilities::default()
            },
            cx,
        )
        .await
    }

    /// Writes `others` next to the edited file and gives the project an index
    /// of them and of `edited`, the edited file's text.
    async fn install_index(
        cx: &mut EditorLspTestContext,
        edited: (&str, &str),
        others: &[(&str, &str)],
    ) -> tempfile::TempDir {
        let project = cx.update_workspace(|workspace, _, _| workspace.project().clone());
        let fs = cx.update_workspace(|workspace, _, cx| workspace.project().read(cx).fs().clone());
        for (path, text) in others {
            fs.as_fake()
                .insert_file(
                    EditorLspTestContext::root_path().join(path),
                    text.as_bytes().to_vec(),
                )
                .await;
        }
        cx.executor().run_until_parked();
        let directory = tempfile::tempdir().expect("a temporary directory");
        let mut files = vec![edited];
        files.extend_from_slice(others);
        let index = build_index_for_tests(directory.path(), &files).expect("building the index");
        cx.update_workspace(|_, _, cx| {
            let worktree_id = project
                .read(cx)
                .worktrees(cx)
                .next()
                .expect("a worktree")
                .read(cx)
                .id();
            project.update(cx, |project, cx| {
                project.symbol_index_store().update(cx, |store, cx| {
                    store.insert_index_for_tests(worktree_id, index, cx)
                })
            });
        });
        directory
    }

    fn active_editor(cx: &mut EditorLspTestContext) -> gpui::Entity<Editor> {
        cx.update_workspace(|workspace, _, cx| {
            workspace
                .active_item_as::<Editor>(cx)
                .expect("an active editor")
        })
    }

    fn active_path(cx: &mut EditorLspTestContext) -> String {
        let editor = active_editor(cx);
        cx.update_workspace(|_, _, cx| {
            let buffer = editor
                .read(cx)
                .buffer()
                .read(cx)
                .as_singleton()
                .expect("a singleton buffer");
            let path = buffer
                .read(cx)
                .file()
                .expect("a file")
                .path()
                .as_unix_str()
                .to_string();
            path
        })
    }

    fn active_selection_text(cx: &mut EditorLspTestContext) -> String {
        let editor = active_editor(cx);
        cx.update_workspace(|_, _, cx| {
            editor.update(cx, |editor, cx| {
                let snapshot = editor.display_snapshot(cx);
                let selection = editor
                    .selections
                    .newest::<language::Point>(&snapshot)
                    .range();
                editor
                    .buffer()
                    .read(cx)
                    .snapshot(cx)
                    .text_for_range(selection)
                    .collect::<String>()
            })
        })
    }

    async fn go_to_definition(cx: &mut EditorLspTestContext) -> Navigated {
        cx.update_editor(|editor, window, cx| {
            editor.go_to_definition(&GoToDefinition::default(), window, cx)
        })
        .await
        .expect("go to definition")
    }

    #[gpui::test]
    async fn test_empty_language_server_answer_falls_back_on_the_index(cx: &mut TestAppContext) {
        let mut cx = c_context(cx).await;
        cx.set_state("int main(void) { return ˇfoo(); }\n");
        let _index = install_index(
            &mut cx,
            ("dir/file.c", "int main(void) { return foo(); }\n"),
            &[("dir/other.c", "int foo(void) { return 1; }\n")],
        )
        .await;
        let mut requests = cx
            .lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(
                |_, _| async move { Ok(None) },
            );

        assert_eq!(go_to_definition(&mut cx).await, Navigated::Yes);
        requests
            .next()
            .await
            .expect("the language server is asked first");
        assert_eq!(active_path(&mut cx), "dir/other.c");
        assert_eq!(active_selection_text(&mut cx), "foo");
        assert!(
            has_name_match_notice(&mut cx),
            "a jump by name match says so"
        );
    }

    fn has_name_match_notice(cx: &mut EditorLspTestContext) -> bool {
        cx.update_workspace(|workspace, _, _| {
            workspace.has_notification(&NotificationId::unique::<super::NameMatchJump>())
        })
    }

    fn c_language_with_grammar() -> Language {
        Language::new(
            LanguageConfig {
                name: "C".into(),
                matcher: LanguageMatcher {
                    path_suffixes: vec!["c".into()],
                    ..LanguageMatcher::default()
                }
                .into(),
                ..LanguageConfig::default()
            },
            Some(tree_sitter_c::LANGUAGE.into()),
        )
        .with_injection_query(
            r#"
            (preproc_function_def
              value: (preproc_arg) @injection.content
              (#set! injection.language "c"))
            "#,
        )
        .expect("a valid query")
    }

    #[gpui::test]
    async fn test_words_in_comments_and_strings_are_not_looked_up_by_name(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorLspTestContext::new(
            c_language_with_grammar(),
            lsp::ServerCapabilities {
                definition_provider: Some(lsp::OneOf::Left(true)),
                ..lsp::ServerCapabilities::default()
            },
            cx,
        )
        .await;
        let text = "#include \"foo.h\"\n#define CALL foo()\n/* see foo */\nconst char *s = \"foo\";\nchar c = 'f';\nint main(void) { return foo(); } // foo\n";
        cx.set_state(&format!("ˇ{text}"));
        let _index = install_index(
            &mut cx,
            ("dir/file.c", text),
            &[
                ("dir/other.c", "int foo(void) { return 1; }\n"),
                ("dir/defs.c", "int f(void) { return 2; }\n"),
            ],
        )
        .await;
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(
                |_, _| async move { Ok(None) },
            );
        cx.executor().run_until_parked();

        let original = active_editor(&mut cx);
        // The cursor goes on the last character of `needle`.
        let place_cursor = |cx: &mut EditorLspTestContext, needle: &str| {
            let offset = text.find(needle).expect("the needle is in the text") + needle.len() - 1;
            cx.update_workspace(|workspace, window, cx| {
                workspace.activate_item(&original, true, true, window, cx);
            });
            cx.set_state(&format!("{}ˇ{}", &text[..offset], &text[offset..]));
            cx.executor().run_until_parked();
        };

        for (needle, why) in [
            ("see foo", "in a block comment"),
            ("s = \"foo", "in a string"),
            ("// foo", "in a line comment"),
            ("'f", "in a character literal"),
        ] {
            place_cursor(&mut cx, needle);
            assert_eq!(go_to_definition(&mut cx).await, Navigated::No, "{why}");
            assert_eq!(active_path(&mut cx), "dir/file.c", "{why}");
        }
        assert!(!has_name_match_notice(&mut cx));

        for (needle, why) in [
            ("CALL foo", "in a macro's body"),
            ("#include \"foo", "in an #include's path, as before"),
            ("return foo", "in code"),
        ] {
            place_cursor(&mut cx, needle);
            assert_eq!(go_to_definition(&mut cx).await, Navigated::Yes, "{why}");
            assert_eq!(active_path(&mut cx), "dir/other.c", "{why}");
        }
    }

    #[gpui::test]
    async fn test_the_definition_is_gone_to_rather_than_its_prototypes(cx: &mut TestAppContext) {
        let mut cx = c_context(cx).await;
        cx.set_state("int main(void) { return ˇfoo(); }\n");
        let _index = install_index(
            &mut cx,
            ("dir/file.c", "int main(void) { return foo(); }\n"),
            &[
                ("dir/other.c", "int foo(void) { return 1; }\n"),
                ("dir/foo.h", "int foo(void);\n"),
                ("dir/again.h", "extern int foo(void);\n"),
            ],
        )
        .await;
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(
                |_, _| async move { Ok(None) },
            );

        assert_eq!(go_to_definition(&mut cx).await, Navigated::Yes);
        assert_eq!(active_path(&mut cx), "dir/other.c", "no list of prototypes");
        assert_eq!(active_selection_text(&mut cx), "foo");
    }

    #[gpui::test]
    async fn test_language_server_answer_is_used_as_it_is(cx: &mut TestAppContext) {
        let mut cx = c_context(cx).await;
        cx.set_state("int main(void) { return ˇfoo(); }\nint foo(void) { return 0; }\n");
        let _index = install_index(
            &mut cx,
            (
                "dir/file.c",
                "int main(void) { return foo(); }\nint foo(void) { return 0; }\n",
            ),
            &[("dir/other.c", "int foo(void) { return 1; }\n")],
        )
        .await;
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(|params, _| async move {
                Ok(Some(lsp::GotoDefinitionResponse::Scalar(lsp::Location {
                    uri: params.text_document_position_params.text_document.uri,
                    range: lsp::Range::new(lsp::Position::new(1, 4), lsp::Position::new(1, 7)),
                })))
            });

        assert_eq!(go_to_definition(&mut cx).await, Navigated::Yes);
        cx.assert_editor_state(
            "int main(void) { return foo(); }\nint «fooˇ»(void) { return 0; }\n",
        );
        let editors =
            cx.update_workspace(|workspace, _, cx| workspace.items_of_type::<Editor>(cx).count());
        assert_eq!(editors, 1, "the index's candidate in other.c is not opened");
        assert!(!has_name_match_notice(&mut cx));
    }

    #[gpui::test]
    async fn test_language_server_pointing_back_at_the_name_falls_back_on_the_index(
        cx: &mut TestAppContext,
    ) {
        let mut cx = c_context_for(c_language_with_grammar(), cx).await;
        cx.set_state("int main(void) { return ˇfoo(); }\n");
        let _index = install_index(
            &mut cx,
            ("dir/file.c", "int main(void) { return foo(); }\n"),
            &[("dir/other.c", "int foo(void) { return 1; }\n")],
        )
        .await;
        // What clangd answers for a call it takes for an implicit declaration.
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(|params, _| async move {
                Ok(Some(lsp::GotoDefinitionResponse::Scalar(lsp::Location {
                    uri: params.text_document_position_params.text_document.uri,
                    range: lsp::Range::new(lsp::Position::new(0, 24), lsp::Position::new(0, 27)),
                })))
            });

        assert_eq!(go_to_definition(&mut cx).await, Navigated::Yes);
        assert_eq!(active_path(&mut cx), "dir/other.c");
        assert_eq!(active_selection_text(&mut cx), "foo");
        assert!(has_name_match_notice(&mut cx));
    }

    #[gpui::test]
    async fn test_language_server_pointing_back_at_a_definition_is_kept(cx: &mut TestAppContext) {
        let mut cx = c_context_for(c_language_with_grammar(), cx).await;
        let text = "int foo(void) { return 0; }\n";
        cx.set_state("int ˇfoo(void) { return 0; }\n");
        let _index = install_index(
            &mut cx,
            ("dir/file.c", text),
            &[("dir/other.c", "int foo(void) { return 1; }\n")],
        )
        .await;
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(|params, _| async move {
                Ok(Some(lsp::GotoDefinitionResponse::Scalar(lsp::Location {
                    uri: params.text_document_position_params.text_document.uri,
                    range: lsp::Range::new(lsp::Position::new(0, 4), lsp::Position::new(0, 7)),
                })))
            });

        go_to_definition(&mut cx).await;
        assert_eq!(active_path(&mut cx), "dir/file.c");
        let editors =
            cx.update_workspace(|workspace, _, cx| workspace.items_of_type::<Editor>(cx).count());
        assert_eq!(editors, 1, "the namesake in other.c is not opened");
        assert!(!has_name_match_notice(&mut cx));
    }

    #[gpui::test]
    async fn test_language_server_pointing_back_at_a_local_declaration_is_kept(
        cx: &mut TestAppContext,
    ) {
        let mut cx = c_context_for(c_language_with_grammar(), cx).await;
        let text = "int main(void) { int foo = 0; return foo; }
";
        cx.set_state(
            "int main(void) { int ˇfoo = 0; return foo; }
",
        );
        let _index = install_index(
            &mut cx,
            ("dir/file.c", text),
            &[(
                "dir/other.c",
                "int foo(void) { return 1; }
",
            )],
        )
        .await;
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(|params, _| async move {
                Ok(Some(lsp::GotoDefinitionResponse::Scalar(lsp::Location {
                    uri: params.text_document_position_params.text_document.uri,
                    range: lsp::Range::new(lsp::Position::new(0, 21), lsp::Position::new(0, 24)),
                })))
            });

        go_to_definition(&mut cx).await;
        assert_eq!(active_path(&mut cx), "dir/file.c");
        let editors =
            cx.update_workspace(|workspace, _, cx| workspace.items_of_type::<Editor>(cx).count());
        assert_eq!(
            editors, 1,
            "a local variable is not taken for the function of the same name"
        );
        assert!(!has_name_match_notice(&mut cx));
    }

    #[gpui::test]
    async fn test_static_definition_in_the_same_file_wins(cx: &mut TestAppContext) {
        let mut cx = c_context(cx).await;
        let text = "static int helper(void) { return 0; }\nint main(void) { return helper(); }\n";
        cx.set_state(
            "static int helper(void) { return 0; }\nint main(void) { return ˇhelper(); }\n",
        );
        let _index = install_index(
            &mut cx,
            ("dir/file.c", text),
            &[("dir/other.c", "static int helper(void) { return 1; }\n")],
        )
        .await;
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(
                |_, _| async move { Ok(None) },
            );

        assert_eq!(go_to_definition(&mut cx).await, Navigated::Yes);
        cx.assert_editor_state(
            "static int «helperˇ»(void) { return 0; }\nint main(void) { return helper(); }\n",
        );
    }

    #[gpui::test]
    async fn test_no_language_server_answer_in_time_falls_back_on_the_index(
        cx: &mut TestAppContext,
    ) {
        let mut cx = c_context(cx).await;
        cx.set_state("int main(void) { return ˇfoo(); }\n");
        let _index = install_index(
            &mut cx,
            ("dir/file.c", "int main(void) { return foo(); }\n"),
            &[("dir/other.c", "int foo(void) { return 1; }\n")],
        )
        .await;
        let (answer_now, answer_later) = futures::channel::oneshot::channel::<()>();
        let answer_later = futures::FutureExt::shared(answer_later);
        let _requests = cx
            .lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(move |params, _| {
                let answer_later = answer_later.clone();
                async move {
                    answer_later.await.ok();
                    Ok(Some(lsp::GotoDefinitionResponse::Scalar(lsp::Location {
                        uri: params.text_document_position_params.text_document.uri,
                        range: lsp::Range::new(lsp::Position::new(0, 4), lsp::Position::new(0, 8)),
                    })))
                }
            });
        // Shorter than the default, so that the index is seen to answer
        // before the test's language server request ends in any other way.
        cx.update(|_, cx| {
            use gpui::UpdateGlobal as _;
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .project
                        .symbol_index
                        .get_or_insert_default()
                        .language_server_timeout_ms = Some(500);
                });
            });
        });

        let navigation = cx.update_editor(|editor, window, cx| {
            editor.go_to_definition(&GoToDefinition::default(), window, cx)
        });
        // Awaiting in a test lets the clock jump to the next timer, which could
        // be the request's own timeout, so the steps below only run what is
        // due and look at the result without awaiting.
        cx.executor().advance_clock(Duration::from_millis(400));
        cx.executor().run_until_parked();
        assert_eq!(
            active_path(&mut cx),
            "dir/file.c",
            "the language server still has time to answer"
        );
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.executor().run_until_parked();
        assert_eq!(active_path(&mut cx), "dir/other.c");
        assert!(matches!(
            futures::FutureExt::now_or_never(navigation),
            Some(Ok(Navigated::Yes))
        ));

        // The language server's late answer does not move the cursor again.
        answer_now.send(()).ok();
        cx.executor().run_until_parked();
        assert_eq!(active_path(&mut cx), "dir/other.c");
        assert_eq!(active_selection_text(&mut cx), "foo");
    }

    #[gpui::test]
    async fn test_several_name_matches_are_listed_as_such(cx: &mut TestAppContext) {
        let mut cx = c_context(cx).await;
        cx.set_state("int main(void) { return ˇfoo(); }\n");
        let _index = install_index(
            &mut cx,
            ("dir/file.c", "int main(void) { return foo(); }\n"),
            &[
                ("dir/one.c", "int foo(void) { return 1; }\n"),
                ("dir/two.c", "int foo(void) { return 2; }\n"),
            ],
        )
        .await;
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(
                |_, _| async move { Ok(None) },
            );

        for (catalog, expected) in [
            (None, "Definitions (name match) for foo"),
            (
                Some(i18n_catalog::test_support::bundled_catalog("ja")),
                "foo の定義 (名前一致)",
            ),
        ] {
            let _locale = i18n::test_support::LocaleOverride::new(
                catalog.map(|catalog| catalog as &'static dyn i18n::Catalog),
            );
            let original = active_editor(&mut cx);
            assert_eq!(go_to_definition(&mut cx).await, Navigated::Yes);
            let list = active_editor(&mut cx);
            assert_ne!(list, original, "the candidates open in a list");
            let title = cx
                .update_workspace(|_, _, cx| list.read(cx).buffer().read(cx).title(cx).to_string());
            assert_eq!(title, expected);
            cx.update_workspace(|workspace, window, cx| {
                workspace.activate_item(&original, true, true, window, cx);
            });
            cx.executor().run_until_parked();
        }
    }

    #[gpui::test]
    async fn test_other_languages_do_not_use_the_index(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorLspTestContext::new_rust(
            lsp::ServerCapabilities {
                definition_provider: Some(lsp::OneOf::Left(true)),
                ..lsp::ServerCapabilities::default()
            },
            cx,
        )
        .await;
        cx.set_state("fn main() { ˇfoo(); }\n");
        let _index = install_index(
            &mut cx,
            ("dir/file.rs", "fn main() { foo(); }\n"),
            &[("dir/other.c", "int foo(void) { return 1; }\n")],
        )
        .await;
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(
                |_, _| async move { Ok(None) },
            );

        assert_eq!(go_to_definition(&mut cx).await, Navigated::No);
        let editors =
            cx.update_workspace(|workspace, _, cx| workspace.items_of_type::<Editor>(cx).count());
        assert_eq!(editors, 1);
    }

    /// The language server answers both "go to definition" and "go to declaration" with
    /// `answers`: the path, some text in that file, and the name inside that text.
    struct DeclarationTest {
        cx: EditorLspTestContext,
        _index: tempfile::TempDir,
    }

    impl DeclarationTest {
        /// `state` is the text of `dir/file.c` with the cursor.
        async fn new(
            state: &str,
            others: &[(&str, &str)],
            answers: &[(&str, &str, &str)],
            cx: &mut TestAppContext,
        ) -> Self {
            init_test(cx, |_| {});
            let cx = EditorLspTestContext::new(
                c_language_with_grammar(),
                lsp::ServerCapabilities {
                    definition_provider: Some(lsp::OneOf::Left(true)),
                    declaration_provider: Some(lsp::DeclarationCapability::Simple(true)),
                    ..lsp::ServerCapabilities::default()
                },
                cx,
            )
            .await;
            Self::with_context(cx, "dir/file.c", state, others, answers).await
        }

        async fn with_context(
            mut cx: EditorLspTestContext,
            edited: &str,
            state: &str,
            others: &[(&str, &str)],
            answers: &[(&str, &str, &str)],
        ) -> Self {
            cx.set_state(state);
            let text = state.replace('ˇ', "");
            let fs =
                cx.update_workspace(|workspace, _, cx| workspace.project().read(cx).fs().clone());
            for (path, _) in others {
                let path = EditorLspTestContext::root_path().join(path);
                fs.create_dir(path.parent().expect("a parent folder"))
                    .await
                    .expect("creating the folder");
            }
            let index = install_index(&mut cx, (edited, &text), others).await;
            cx.executor().run_until_parked();
            let locations = answers
                .iter()
                .map(|(path, needle, name)| {
                    let content = others
                        .iter()
                        .find(|(other, _)| other == path)
                        .map_or(text.as_str(), |(_, content)| content);
                    let start = content.find(needle).expect("the needle is in the file")
                        + needle.find(name).expect("the name is in the needle");
                    let row = content[..start].matches('\n').count();
                    let column = start - content[..start].rfind('\n').map_or(0, |index| index + 1);
                    lsp::Location {
                        uri: lsp::Uri::from_file_path(EditorLspTestContext::root_path().join(path))
                            .expect("an absolute path"),
                        range: lsp::Range::new(
                            lsp::Position::new(row as u32, column as u32),
                            lsp::Position::new(row as u32, (column + name.len()) as u32),
                        ),
                    }
                })
                .collect::<Vec<_>>();
            cx.lsp
                .set_request_handler::<lsp::request::GotoDefinition, _, _>({
                    let locations = locations.clone();
                    move |_, _| {
                        let locations = locations.clone();
                        async move { Ok(Some(lsp::GotoDefinitionResponse::Array(locations))) }
                    }
                });
            cx.lsp
                .set_request_handler::<lsp::request::GotoDeclaration, _, _>(move |_, _| {
                    let locations = locations.clone();
                    async move { Ok(Some(lsp::GotoDefinitionResponse::Array(locations))) }
                });
            Self { cx, _index: index }
        }

        /// The path gone to and the row in it.
        async fn go(&mut self) -> (String, u32) {
            go_to_definition(&mut self.cx).await;
            self.cx.executor().run_until_parked();
            self.place()
        }

        fn place(&mut self) -> (String, u32) {
            let editor = active_editor(&mut self.cx);
            let row = self.cx.update_workspace(|_, _, cx| {
                editor.update(cx, |editor, cx| {
                    let snapshot = editor.display_snapshot(cx);
                    editor
                        .selections
                        .newest::<language::Point>(&snapshot)
                        .start
                        .row
                })
            });
            (active_path(&mut self.cx), row)
        }

        fn list_title_and_text(&mut self) -> (String, String) {
            let editor = active_editor(&mut self.cx);
            self.cx.update_workspace(|_, _, cx| {
                let buffer = editor.read(cx).buffer().read(cx);
                (buffer.title(cx).to_string(), buffer.snapshot(cx).text())
            })
        }
    }

    const CALL: &str = "#include \"foo.h\"\nint main(void) { return ˇfoo(); }\n";
    const HEADER: &str = "#pragma once\nint foo(void);\n";
    const HEADER_ANSWER: &[(&str, &str, &str)] = &[("dir/foo.h", "foo(void);", "foo")];

    #[gpui::test]
    async fn test_a_prototype_from_the_language_server_leads_to_the_body(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("dir/foo.h", HEADER),
                ("dir/impl.c", "\n\nint foo(void) { return 1; }\n"),
            ],
            HEADER_ANSWER,
            cx,
        )
        .await;

        assert_eq!(test.go().await, ("dir/impl.c".to_string(), 2));
        assert_eq!(active_selection_text(&mut test.cx), "foo");
        assert!(!has_name_match_notice(&mut test.cx));
    }

    #[gpui::test]
    async fn test_ctrl_click_goes_to_the_body_too(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("dir/foo.h", HEADER),
                ("dir/impl.c", "int foo(void) { return 1; }\n"),
            ],
            HEADER_ANSWER,
            cx,
        )
        .await;
        let modifiers = test.cx.update(|_, cx| Modifiers::secondary_key(cx));
        let point = test
            .cx
            .pixel_position("#include \"foo.h\"\nint main(void) { return fˇoo(); }\n");
        test.cx.simulate_mouse_move(point, None, modifiers);
        test.cx.executor().run_until_parked();
        test.cx.assert_editor_text_highlights(
            crate::display_map::HighlightKey::HoveredLinkState,
            "#include \"foo.h\"\nint main(void) { return «fooˇ»(); }\n",
        );
        test.cx.simulate_click(point, modifiers);
        test.cx.executor().run_until_parked();

        assert_eq!(test.place(), ("dir/impl.c".to_string(), 0));
        assert!(!has_name_match_notice(&mut test.cx));
    }

    #[gpui::test]
    async fn test_go_to_declaration_stays_in_the_header(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("dir/foo.h", HEADER),
                ("dir/foo.c", "int foo(void) { return 1; }\n"),
            ],
            HEADER_ANSWER,
            cx,
        )
        .await;
        test.cx
            .update_editor(|editor, window, cx| {
                editor.go_to_declaration(&GoToDeclaration::default(), window, cx)
            })
            .await
            .expect("go to declaration");
        test.cx.executor().run_until_parked();

        assert_eq!(test.place(), ("dir/foo.h".to_string(), 1));
        assert!(!has_name_match_notice(&mut test.cx));
    }

    #[gpui::test]
    async fn test_a_definition_from_the_language_server_is_kept(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("dir/foo.h", HEADER),
                ("dir/foo.c", "int foo(void) { return 1; }\n"),
                ("dir/right.c", "\nint foo(void) { return 2; }\n"),
            ],
            &[("dir/right.c", "foo(void)", "foo")],
            cx,
        )
        .await;
        assert_eq!(test.go().await, ("dir/right.c".to_string(), 1));
        assert!(!has_name_match_notice(&mut test.cx));
    }

    #[gpui::test]
    async fn test_a_definition_that_reads_like_a_prototype_is_kept(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("dir/foo.h", HEADER),
                ("dir/foo.c", "int foo(void) { return 1; }\n"),
                ("dir/old.c", "\n\nint foo(a) int a; { return 3; }\n"),
            ],
            &[("dir/old.c", "foo(a)", "foo")],
            cx,
        )
        .await;
        assert_eq!(test.go().await, ("dir/old.c".to_string(), 2));
        assert!(!has_name_match_notice(&mut test.cx));
    }

    #[gpui::test]
    async fn test_a_declaration_and_a_definition_together_are_kept(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("dir/foo.h", HEADER),
                ("dir/foo.c", "int foo(void) { return 1; }\n"),
                ("dir/right.c", "int foo(void) { return 2; }\n"),
            ],
            &[
                ("dir/foo.h", "foo(void);", "foo"),
                ("dir/right.c", "foo(void)", "foo"),
            ],
            cx,
        )
        .await;
        go_to_definition(&mut test.cx).await;
        let (title, text) = test.list_title_and_text();
        assert_eq!(title, "Definitions for foo");
        assert!(text.contains("return 2") && !text.contains("return 1"));
    }

    #[gpui::test]
    async fn test_several_definitions_of_a_declaration_are_listed(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("dir/foo.h", HEADER),
                ("one/board.c", "int foo(void) { return 1; }\n"),
                ("two/board.c", "int foo(void) { return 2; }\n"),
                ("two/local.c", "static int foo(void) { return 3; }\n"),
            ],
            HEADER_ANSWER,
            cx,
        )
        .await;
        go_to_definition(&mut test.cx).await;
        let (title, text) = test.list_title_and_text();
        assert_eq!(title, "Definitions (name match) for foo");
        assert!(text.contains("return 1") && text.contains("return 2"));
        assert!(!text.contains("return 3"), "another file's static function");
        assert!(!text.contains("pragma"), "the header is not listed");
    }

    #[gpui::test]
    async fn test_the_source_file_of_the_header_is_preferred(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("dir/foo.h", HEADER),
                ("dir/foo.c", "int foo(void) { return 1; }\n"),
                ("dir/mock.c", "int foo(void) { return 2; }\n"),
                ("tests/foo.c", "int foo(void) { return 3; }\n"),
            ],
            HEADER_ANSWER,
            cx,
        )
        .await;
        assert_eq!(test.go().await, ("dir/foo.c".to_string(), 0));
    }

    #[gpui::test]
    async fn test_a_header_in_another_folder_finds_its_source_file(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("include/foo.h", HEADER),
                ("src/foo.c", "int foo(void) { return 1; }\n"),
                ("tests/mock.c", "int foo(void) { return 2; }\n"),
            ],
            &[("include/foo.h", "foo(void);", "foo")],
            cx,
        )
        .await;
        assert_eq!(test.go().await, ("src/foo.c".to_string(), 0));
    }

    #[gpui::test]
    async fn test_folder_and_file_name_disagreeing_are_listed(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("include/foo.h", HEADER),
                ("src/foo.c", "int foo(void) { return 1; }\n"),
                ("include/other.c", "int foo(void) { return 2; }\n"),
            ],
            &[("include/foo.h", "foo(void);", "foo")],
            cx,
        )
        .await;
        go_to_definition(&mut test.cx).await;
        let (_, text) = test.list_title_and_text();
        assert!(text.contains("return 1") && text.contains("return 2"));
    }

    #[gpui::test]
    async fn test_only_a_static_namesake_keeps_the_declaration(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            "#include \"foo.h\"\n#ifdef OTHER\nstatic int foo(void) { return 1; }\n#endif\nint main(void) { return ˇfoo(); }\n",
            &[("dir/foo.h", HEADER)],
            HEADER_ANSWER,
            cx,
        )
        .await;
        assert_eq!(test.go().await, ("dir/foo.h".to_string(), 1));
        assert!(!has_name_match_notice(&mut test.cx));
    }

    #[gpui::test]
    async fn test_from_a_definition_to_its_declaration(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            "#include \"foo.h\"\nint ˇfoo(void) { return 0; }\n",
            &[
                ("dir/foo.h", HEADER),
                ("dir/other.c", "int foo(void) { return 1; }\n"),
            ],
            HEADER_ANSWER,
            cx,
        )
        .await;
        assert_eq!(test.go().await, ("dir/foo.h".to_string(), 1));
    }

    #[gpui::test]
    async fn test_from_a_definition_only_the_index_recognizes(cx: &mut TestAppContext) {
        // Without a syntax tree, as when a macro keeps the grammar from seeing the definition.
        let context = c_context(cx).await;
        let mut test = DeclarationTest::with_context(
            context,
            "dir/file.c",
            "#include \"foo.h\"\nint ˇfoo(void) { return 0; }\n",
            &[
                ("dir/foo.h", HEADER),
                ("dir/other.c", "int foo(void) { return 1; }\n"),
            ],
            HEADER_ANSWER,
        )
        .await;
        assert_eq!(test.go().await, ("dir/foo.h".to_string(), 1));
    }

    #[gpui::test]
    async fn test_from_an_unsaved_definition_to_its_declaration(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            "#include \"foo.h\"\nint ˇfoo(void) { return 0; }\n",
            &[("dir/foo.h", HEADER)],
            HEADER_ANSWER,
            cx,
        )
        .await;
        // The index still has the definition two rows further up.
        test.cx
            .set_state("#include \"foo.h\"\n\n\nint ˇfoo(void) { return 0; }\n");
        test.cx.executor().run_until_parked();
        assert_eq!(test.go().await, ("dir/foo.h".to_string(), 1));
    }

    #[gpui::test]
    async fn test_from_a_prototype_to_the_definition(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            "int ˇfoo(void);\nint main(void) { return foo(); }\n",
            &[("dir/other.c", "int foo(void) { return 1; }\n")],
            &[("dir/file.c", "foo(void);", "foo")],
            cx,
        )
        .await;
        assert_eq!(test.go().await, ("dir/other.c".to_string(), 0));
    }

    #[gpui::test]
    async fn test_an_extern_variable_leads_to_its_definition(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            "#include \"foo.h\"\nint main(void) { return ˇcounter; }\n",
            &[
                ("dir/foo.h", "extern int counter;\n"),
                ("dir/impl.c", "\nint counter = 3;\n"),
                ("dir/bar.c", "int counter(void) { return 1; }\n"),
            ],
            &[("dir/foo.h", "counter;", "counter")],
            cx,
        )
        .await;
        assert_eq!(test.go().await, ("dir/impl.c".to_string(), 1));
    }

    #[gpui::test]
    async fn test_a_forward_declared_struct_leads_to_its_members(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            "#include \"foo.h\"\nint use(struct ˇnode *node);\n",
            &[
                ("dir/foo.h", "struct node;\n"),
                ("dir/impl.c", "\nstruct node { int value; };\n"),
                ("dir/bar.c", "int node(void) { return 1; }\n"),
            ],
            &[("dir/foo.h", "node;", "node")],
            cx,
        )
        .await;
        assert_eq!(test.go().await, ("dir/impl.c".to_string(), 1));
    }

    #[gpui::test]
    async fn test_local_names_are_not_taken_for_declarations(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            "int foo(void);\nint main(int bar) { int foo; return ˇfoo; }\n",
            &[(
                "dir/other.c",
                "int foo(void) { return 1; }\nint bar(void) { return 1; }\n",
            )],
            &[("dir/file.c", "foo; return", "foo")],
            cx,
        )
        .await;
        assert_eq!(test.go().await, ("dir/file.c".to_string(), 1));
        assert!(!has_name_match_notice(&mut test.cx));
    }

    #[gpui::test]
    async fn test_a_prototype_moved_by_unsaved_edits_is_recognized(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            "ˇint foo(void);\nint main(void) { return foo(); }\n",
            &[("dir/foo.c", "int foo(void) { return 1; }\n")],
            &[],
            cx,
        )
        .await;
        test.cx
            .set_state("\n\n\nint foo(void);\nint main(void) { return ˇfoo(); }\n");
        test.cx
            .lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(|params, _| async move {
                Ok(Some(lsp::GotoDefinitionResponse::Scalar(lsp::Location {
                    uri: params.text_document_position_params.text_document.uri,
                    range: lsp::Range::new(lsp::Position::new(3, 4), lsp::Position::new(3, 7)),
                })))
            });
        test.cx.executor().run_until_parked();
        assert_eq!(test.go().await, ("dir/foo.c".to_string(), 0));
    }

    fn cpp_language() -> Language {
        Language::new(
            LanguageConfig {
                name: "C++".into(),
                matcher: LanguageMatcher {
                    path_suffixes: vec!["cpp".into(), "h".into()],
                    ..LanguageMatcher::default()
                }
                .into(),
                ..LanguageConfig::default()
            },
            Some(tree_sitter_cpp::LANGUAGE.into()),
        )
    }

    #[gpui::test]
    async fn test_a_member_function_leads_to_its_own_class(cx: &mut TestAppContext) {
        // Without a namespace or a template, the index reads the header as C.
        const BOX: &str = "class Box {\npublic:\n  void set(int value);\n};\n";
        const NAMESPACED_BOX: &str =
            "namespace n { class Box {\npublic:\n  void set(int value);\n}; }\n";
        const FREE: &str = "\n\nvoid set(int value);\n";
        for (others, expected) in [
            (
                [
                    ("dir/box.h", BOX),
                    ("src/a.cpp", "\nvoid Box::set(int value) {}\n"),
                    ("src/b.cpp", "void Lid::set(int value) {}\n"),
                ],
                ("src/a.cpp".to_string(), 1),
            ),
            (
                [
                    ("dir/box.h", NAMESPACED_BOX),
                    ("src/a.cpp", "\nvoid n::Box::set(int value) {}\n"),
                    ("src/b.cpp", "void Lid::set(int value) {}\n"),
                ],
                ("src/a.cpp".to_string(), 1),
            ),
            (
                [
                    ("dir/box.h", FREE),
                    ("src/a.cpp", "\nvoid set(int value) {}\n"),
                    ("src/b.cpp", "void Lid::set(int value) {}\n"),
                ],
                ("src/a.cpp".to_string(), 1),
            ),
            (
                [
                    ("dir/box.h", BOX),
                    ("src/a.cpp", "int unrelated;\n"),
                    ("src/b.cpp", "void Lid::set(int value) {}\n"),
                ],
                ("dir/box.h".to_string(), 2),
            ),
        ] {
            let context = c_context_for(cpp_language(), cx).await;
            let mut test = DeclarationTest::with_context(
                context,
                "dir/file.cpp",
                "#include \"box.h\"\nvoid use(Box &box) { box.ˇset(1); }\n",
                &others,
                &[("dir/box.h", "set(int value);", "set")],
            )
            .await;
            assert_eq!(test.go().await, expected);
        }
    }

    /// The language server has no answer. `text` has a `|` in front of each name to go from.
    async fn check_jumps_without_a_language_server_answer(
        language: Language,
        edited: &str,
        text: &str,
        others: &[(&str, &str)],
        expected: &[Option<(&str, u32)>],
        cx: &mut TestAppContext,
    ) {
        let context = c_context_for(language, cx).await;
        let plain = text.replace('|', "");
        let mut test =
            DeclarationTest::with_context(context, edited, &format!("ˇ{plain}"), others, &[]).await;
        let original = active_editor(&mut test.cx);
        let mut segments = text.split('|');
        let mut offset = segments.next().map_or(0, str::len);
        let mut places = Vec::new();
        for segment in segments {
            test.cx.update_workspace(|workspace, window, cx| {
                workspace.activate_item(&original, true, true, window, cx);
            });
            test.cx
                .set_state(&format!("{}ˇ{}", &plain[..offset], &plain[offset..]));
            test.cx.executor().run_until_parked();
            let navigated = go_to_definition(&mut test.cx).await;
            test.cx.executor().run_until_parked();
            places.push((navigated == Navigated::Yes).then(|| test.place()));
            offset += segment.len();
        }
        let expected = expected
            .iter()
            .map(|place| place.map(|(path, row)| (path.to_string(), row)))
            .collect::<Vec<_>>();
        assert_eq!(places, expected);
    }

    #[gpui::test]
    async fn test_a_member_is_not_taken_for_a_function_or_a_global(cx: &mut TestAppContext) {
        check_jumps_without_a_language_server_answer(
            c_language_with_grammar(),
            "dir/file.c",
            concat!(
                "#include \"foo.h\"\n",
                "#define OPEN(f) (f)->ops->|open(f)\n",
                "int use(struct file *file, struct lost *lost) {\n",
                "  file->ops->|open(file);\n",
                "  file->|flags = 1;\n",
                "  lost->|open(file);\n",
                "  lost->|alias = 1;\n",
                "  |open(file);\n",
                "  return |flags;\n",
                "}\n",
                "struct ops ops = { .|open = use };\n",
            ),
            &[
                (
                    "dir/foo.h",
                    "struct ops {\n  int size;\n  int (*open)(struct file *);\n};\nstruct file {\n  struct ops *ops;\n  int flags;\n};\n#define alias real.alias\n",
                ),
                ("dir/other.c", "int flags;\nint open(struct file *file) { return 1; }\n"),
            ],
            &[
                None,
                Some(("dir/foo.h", 2)),
                Some(("dir/foo.h", 6)),
                None,
                Some(("dir/foo.h", 8)),
                Some(("dir/other.c", 1)),
                Some(("dir/other.c", 0)),
                Some(("dir/foo.h", 2)),
            ],
            cx,
        )
        .await;
    }

    #[gpui::test]
    async fn test_a_type_and_a_function_of_one_name_are_told_apart(cx: &mut TestAppContext) {
        check_jumps_without_a_language_server_answer(
            c_language_with_grammar(),
            "dir/file.c",
            concat!(
                "int use(struct |stat *s, |pair *p) {\n",
                "  return |stat(s);\n",
                "}\n",
                "union |stat *u;\n",
            ),
            &[
                ("dir/a.h", "\nstruct stat { int size; };\n"),
                (
                    "dir/b.c",
                    "int stat(struct stat *s) { return 1; }\nint pair(void) { return 1; }\n",
                ),
                (
                    "dir/c.h",
                    "\n\ntypedef struct pair {\n  int x;\n\n\n\n\n\n\n\n} pair;\n",
                ),
            ],
            &[
                Some(("dir/a.h", 1)),
                Some(("dir/c.h", 2)),
                Some(("dir/b.c", 0)),
                None,
            ],
            cx,
        )
        .await;
    }

    #[gpui::test]
    async fn test_a_member_moved_by_unsaved_edits_is_found(cx: &mut TestAppContext) {
        // The index has the text of `edited` as it was before `set_state`.
        let mut test = DeclarationTest::new(
            "ˇstruct file { int flags; };\n",
            &[("dir/other.c", "int added;\n")],
            &[],
            cx,
        )
        .await;
        test.cx.set_state(
            "struct file {\n  int flags;\n  int added;\n};\nint use(struct file *file) { return file->ˇadded; }\n",
        );
        test.cx.executor().run_until_parked();
        assert_eq!(test.go().await, ("dir/file.c".to_string(), 2));
    }

    #[gpui::test]
    async fn test_a_called_member_function_leads_to_its_own_class(cx: &mut TestAppContext) {
        check_jumps_without_a_language_server_answer(
            cpp_language(),
            "dir/file.cpp",
            concat!(
                "class Box {\npublic:\n  void set(int value);\n  void only_declared();\n};\n",
                "void use(Box &box, Unknown &unknown) {\n",
                "  box.|set(1);\n",
                "  box.|only_declared();\n",
                "  unknown.|clear();\n",
                "  |Point(1, 2);\n",
                "}\n",
            ),
            &[
                (
                    "dir/a.cpp",
                    "void set(int value) {}\nvoid Lid::set(int value) {}\n",
                ),
                ("dir/b.cpp", "\n\nvoid Box::set(int value) {}\n"),
                ("dir/c.cpp", "\nvoid Tray::clear() {}\nvoid clear() {}\n"),
                ("dir/d.cpp", "\nstruct Point { int x; int y; };\n"),
            ],
            &[
                Some(("dir/b.cpp", 2)),
                Some(("dir/file.cpp", 3)),
                Some(("dir/c.cpp", 1)),
                Some(("dir/d.cpp", 1)),
            ],
            cx,
        )
        .await;
    }

    /// The path of the file the cursor is in, in a list.
    fn path_of_cursor(cx: &mut EditorLspTestContext) -> String {
        let editor = active_editor(cx);
        cx.update_workspace(|_, _, cx| {
            let editor = editor.read(cx);
            let head = editor.selections.newest_anchor().head();
            let (buffer, _) = editor
                .buffer()
                .read(cx)
                .text_anchor_for_position(head, cx)
                .expect("a buffer under the cursor");
            let file = buffer.read(cx).file().expect("a file").clone();
            file.path().as_unix_str().to_string()
        })
    }

    #[gpui::test]
    async fn test_a_list_starts_at_the_closest_definition(cx: &mut TestAppContext) {
        for (include, expected) in [
            ("", "dir/sub/foo.h"),
            ("#include <far/foo.h>\n", "zone/far/foo.h"),
        ] {
            let mut test = DeclarationTest::new(
                &format!("{include}int main(void) {{ return ˇfoo(); }}\n"),
                &[
                    ("arch/foo.h", "static int foo(void) { return 1; }\n"),
                    ("dir/sub/deep/foo.h", "static int foo(void) { return 2; }\n"),
                    ("dir/sub/foo.h", "static int foo(void) { return 3; }\n"),
                    ("zone/far/foo.h", "static int foo(void) { return 4; }\n"),
                ],
                &[],
                cx,
            )
            .await;
            go_to_definition(&mut test.cx).await;
            test.cx.executor().run_until_parked();
            let (title, text) = test.list_title_and_text();
            assert_eq!(title, "Definitions (name match) for foo");
            let order = ["return 1", "return 2", "return 3", "return 4"]
                .map(|needle| text.find(needle).expect("every definition is listed"));
            assert!(order.is_sorted(), "the list itself stays in path order");
            assert_eq!(path_of_cursor(&mut test.cx), expected);
            assert_eq!(active_selection_text(&mut test.cx), "foo");
        }
    }

    #[gpui::test]
    async fn test_what_is_left_out_of_many_definitions_is_far_away(cx: &mut TestAppContext) {
        let far = (0..super::MAX_CANDIDATES + 5)
            .map(|index| format!("arch/a{index:03}.c"))
            .collect::<Vec<_>>();
        let mut others = far
            .iter()
            .map(|path| (path.as_str(), "int foo(void) { return 1; }\n"))
            .collect::<Vec<_>>();
        others.push(("dir/sub/near.c", "int foo(void) { return 2; }\n"));
        let mut test = DeclarationTest::new(CALL, &others, &[], cx).await;
        go_to_definition(&mut test.cx).await;
        let (_, text) = test.list_title_and_text();
        assert!(text.contains("return 2"));
        assert_eq!(
            text.matches("return").count(),
            super::MAX_CANDIDATES,
            "the closest ones are listed"
        );
    }

    #[gpui::test]
    async fn test_hovering_opens_one_definition_and_clicking_the_rest(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[
                ("arch/one.c", "int foo(void) { return 1; }\n"),
                ("dir/two.c", "int foo(void) { return 2; }\n"),
                ("zone/three.c", "int foo(void) { return 3; }\n"),
            ],
            &[],
            cx,
        )
        .await;
        let opened_buffers = |cx: &mut EditorLspTestContext| {
            cx.update_workspace(|workspace, _, cx| {
                workspace.project().read(cx).opened_buffers(cx).len()
            })
        };
        assert_eq!(opened_buffers(&mut test.cx), 1);

        let modifiers = test.cx.update(|_, cx| Modifiers::secondary_key(cx));
        let point = test
            .cx
            .pixel_position("#include \"foo.h\"\nint main(void) { return fˇoo(); }\n");
        test.cx.simulate_mouse_move(point, None, modifiers);
        test.cx.executor().run_until_parked();
        test.cx.assert_editor_text_highlights(
            crate::display_map::HighlightKey::HoveredLinkState,
            "#include \"foo.h\"\nint main(void) { return «fooˇ»(); }\n",
        );
        assert_eq!(opened_buffers(&mut test.cx), 2, "only the closest one");

        test.cx.simulate_click(point, modifiers);
        test.cx.executor().run_until_parked();
        let (title, text) = test.list_title_and_text();
        assert_eq!(title, "Definitions (name match) for foo");
        for needle in ["return 1", "return 2", "return 3"] {
            assert!(text.contains(needle), "{needle} is listed");
        }
        assert_eq!(path_of_cursor(&mut test.cx), "dir/two.c");
    }

    #[gpui::test]
    async fn test_clicking_a_definition_lists_its_namesakes(cx: &mut TestAppContext) {
        // The closest match, the one opened for the hover, is the clicked name itself.
        let mut test = DeclarationTest::new(
            "ˇint foo(void) { return 0; }\n",
            &[
                ("arch/one.c", "int foo(void) { return 1; }\n"),
                ("zone/three.c", "int foo(void) { return 3; }\n"),
            ],
            &[],
            cx,
        )
        .await;
        let modifiers = test.cx.update(|_, cx| Modifiers::secondary_key(cx));
        let point = test.cx.pixel_position("int fˇoo(void) { return 0; }\n");
        test.cx.simulate_mouse_move(point, None, modifiers);
        test.cx.executor().run_until_parked();
        test.cx.simulate_click(point, modifiers);
        test.cx.executor().run_until_parked();
        let (_, text) = test.list_title_and_text();
        assert!(text.contains("return 1") && text.contains("return 3"));
        assert!(!text.contains("return 0"));
    }

    impl DeclarationTest {
        /// Makes the language server answer `delay` after it is asked, with nothing or with the
        /// start of `dir/file.c`.
        fn answer_after(&mut self, delay: Duration, has_answer: bool) {
            let executor = self.cx.executor();
            self.cx
                .lsp
                .set_request_handler::<lsp::request::GotoDefinition, _, _>(move |params, _| {
                    let timer = executor.timer(delay);
                    async move {
                        timer.await;
                        Ok(has_answer.then(|| {
                            lsp::GotoDefinitionResponse::Scalar(lsp::Location {
                                uri: params.text_document_position_params.text_document.uri,
                                range: lsp::Range::new(
                                    lsp::Position::new(0, 0),
                                    lsp::Position::new(0, 1),
                                ),
                            })
                        }))
                    }
                });
        }

        /// How many milliseconds after "go to definition" the cursor moves, in steps of 50.
        fn milliseconds_to_jump(&mut self) -> Option<u64> {
            let before = self.place();
            let navigation = self.cx.update_editor(|editor, window, cx| {
                editor.go_to_definition(&GoToDefinition::default(), window, cx)
            });
            for step in 0..60 {
                self.cx.executor().run_until_parked();
                let editor = active_editor(&mut self.cx);
                let is_list = self
                    .cx
                    .update_workspace(|_, _, cx| !editor.read(cx).buffer().read(cx).is_singleton());
                if is_list || self.place() != before {
                    drop(navigation);
                    return Some(step * 50);
                }
                self.cx.executor().advance_clock(Duration::from_millis(50));
            }
            None
        }
    }

    const SLOW: Duration = Duration::from_secs(60);

    #[gpui::test]
    async fn test_a_certain_match_does_not_wait_for_a_slow_language_server(
        cx: &mut TestAppContext,
    ) {
        const FOO: (&str, &str) = ("dir/foo.c", "int foo(void) { return 1; }\n");
        const TYPES: (&str, &str) = (
            "dir/types.h",
            "struct ops { int (*open)(void); };\nstruct file { struct ops *ops; };\n",
        );
        const OTHER_OPS: (&str, &str) = ("arch/types.h", "struct ops { int open; };\n");
        let call = "\nint main(void) { return ˇfoo(); }\n";
        let member = "\nint use(struct file *file) { return file->ops->ˇopen(); }\n";
        let mut unexpected = Vec::new();
        for (name, state, others, expected) in [
            ("a call", call, vec![FOO], 400),
            (
                "a call of a function declared in a header too",
                call,
                vec![FOO, ("dir/foo.h", "int foo(void);\n")],
                400,
            ),
            (
                "a call of either of two functions",
                call,
                vec![FOO, ("dir/bar.c", "int foo(void) { return 2; }\n")],
                1500,
            ),
            (
                "a call of a function only declared",
                call,
                vec![("dir/foo.h", "int foo(void);\n")],
                1500,
            ),
            (
                "a call of a static function",
                call,
                vec![("dir/foo.h", "static int foo(void) { return 1; }\n")],
                1500,
            ),
            (
                "a call of a parameter",
                "\nint main(int (*foo)(void)) { return ˇfoo(); }\n",
                vec![FOO],
                1500,
            ),
            (
                "a call of a local variable",
                "\nint main(void) { int (*foo)(void) = 0; if (1) { return ˇfoo(); } }\n",
                vec![FOO],
                1500,
            ),
            (
                "a call next to a prototype",
                "\nint main(void) { int *foo(void); return *ˇfoo(); }\n",
                vec![FOO],
                400,
            ),
            (
                "a name that may be a local variable's",
                "\nint main(void) { return ˇfoo; }\n",
                vec![FOO],
                1500,
            ),
            ("a member", member, vec![TYPES], 400),
            (
                "a member of either of two types",
                member,
                vec![TYPES, OTHER_OPS],
                1500,
            ),
            (
                "a member of a global",
                "\nint use(void) { return files->ops->ˇopen(); }\n",
                vec![TYPES, ("dir/files.c", "struct file *files;\n")],
                1500,
            ),
            (
                "a type",
                "\nint use(struct ˇfile *file);\n",
                vec![TYPES],
                400,
            ),
            (
                "a type of a function's name",
                "\nint use(struct ˇfoo *foo);\n",
                vec![FOO, ("dir/foo.h", "\n\nstruct foo { int x; };\n")],
                400,
            ),
        ] {
            let mut test = DeclarationTest::new(state, &others, &[], cx).await;
            test.answer_after(SLOW, false);
            let milliseconds = test.milliseconds_to_jump();
            if milliseconds != Some(expected) {
                unexpected.push((name, milliseconds));
            }
        }
        assert_eq!(unexpected, []);
    }

    #[gpui::test]
    async fn test_a_match_in_an_unfinished_index_waits(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[("dir/foo.c", "int foo(void) { return 1; }\n")],
            &[],
            cx,
        )
        .await;
        test.answer_after(SLOW, false);
        test.cx.update_workspace(|workspace, _, cx| {
            let project = workspace.project().read(cx);
            let worktree_id = project
                .worktrees(cx)
                .next()
                .expect("a worktree")
                .read(cx)
                .id();
            project
                .symbol_index_store()
                .clone()
                .update(cx, |store, cx| {
                    store.set_status_for_tests(
                        worktree_id,
                        SymbolIndexStatus::Indexing { done: 1, total: 2 },
                        cx,
                    )
                });
        });
        assert_eq!(test.milliseconds_to_jump(), Some(1500));
    }

    #[gpui::test]
    async fn test_the_language_server_is_waited_for_when_the_index_is_not_certain(
        cx: &mut TestAppContext,
    ) {
        const ONE: (&str, &str) = ("dir/one.c", "int foo(void) { return 1; }\n");
        const TWO: (&str, &str) = ("dir/two.c", "int foo(void) { return 2; }\n");
        for (delay, others, expected) in [
            (300, vec![ONE], (300, "dir/file.c")),
            (1000, vec![ONE], (400, "dir/one.c")),
            (1000, vec![ONE, TWO], (1000, "dir/file.c")),
        ] {
            let mut test = DeclarationTest::new(CALL, &others, &[], cx).await;
            test.answer_after(Duration::from_millis(delay), true);
            let milliseconds = test.milliseconds_to_jump();
            assert_eq!(
                (milliseconds, test.place().0.as_str()),
                (Some(expected.0), expected.1)
            );
        }
    }

    #[gpui::test]
    async fn test_a_shorter_language_server_timeout_is_kept_to(cx: &mut TestAppContext) {
        let mut test = DeclarationTest::new(
            CALL,
            &[("dir/foo.c", "int foo(void) { return 1; }\n")],
            &[],
            cx,
        )
        .await;
        test.answer_after(SLOW, false);
        test.cx.update(|_, cx| {
            use gpui::UpdateGlobal as _;
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .project
                        .symbol_index
                        .get_or_insert_default()
                        .language_server_timeout_ms = Some(150);
                });
            });
        });
        assert_eq!(test.milliseconds_to_jump(), Some(150));
    }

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
