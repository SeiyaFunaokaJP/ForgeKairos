//! Render Mermaid diagrams to raster-safe SVG using the editor's colors and font.
//!
//! [`render_to_svg`] draws a diagram with [`merman`], whose native theme takes
//! the editor's palette ([`MermaidTheme`]) and whose raster-safe pipeline
//! leaves nothing `usvg`/`resvg` cannot draw.
//!
//! [`render_to_svg_with_geometry`] also reports where the nodes and labels
//! ended up, read from the SVG by [`postprocess`], so that a click on the
//! picture can be mapped back to the source.

pub mod architecture_model;
pub mod block_model;
pub mod c4_model;
pub mod class_model;
pub mod er_model;
pub mod event_modeling_model;
pub mod flowchart_model;
pub mod gantt_model;
pub mod gitgraph_model;
pub mod ishikawa_model;
pub mod journey_model;
pub mod kanban_model;
pub mod mermaid_model;
pub mod mindmap_model;
pub mod packet_model;
pub mod pie_model;
mod postprocess;
mod preflight;
pub mod quadrant_model;
pub mod radar_model;
mod render;
pub mod requirement_model;
pub mod sankey_model;
pub mod sequence_model;
pub mod state_model;
pub mod timeline_model;
pub mod tree_view_model;
pub mod treemap_model;
pub mod venn_model;
pub mod xychart_model;

use anyhow::{Context as _, Result, anyhow};
use gpui::{Hsla, SvgRenderer};
use merman::theme::{Appearance, ThemeCompiler, ThemeSelection};

#[derive(Debug, Clone)]
pub struct MermaidTheme {
    pub dark_mode: bool,
    pub font_family: String,
    pub background: Hsla,
    pub surface: Hsla,
    pub container: Hsla,
    pub border: Hsla,
    pub text: Hsla,
    pub warning: Hsla,
    pub error: Hsla,
    pub accents: [Hsla; 8],
}

/// How much of an accent goes into an architecture service's card on a dark
/// theme.
const ARCHITECTURE_CARD_TINT: f32 = 0.25;

impl MermaidTheme {
    fn selection(&self) -> Result<ThemeSelection> {
        let appearance = if self.dark_mode {
            Appearance::Dark
        } else {
            Appearance::Light
        };
        // Theme v2 accepts up to eight family names, each at most 64 characters.
        let mut fonts: Vec<_> = self
            .font_family
            .split(',')
            .map(|name| name.trim().trim_matches(['"', '\'']))
            .filter(|name| {
                !name.is_empty()
                    && *name != "sans-serif"
                    && name.chars().count() <= 64
                    && !name.chars().any(char::is_control)
            })
            .take(7)
            .collect();
        if fonts.is_empty() {
            fonts.push("system-ui");
        }
        fonts.push("sans-serif");

        let mut overrides = vec![serde_json::json!({
            "families": ["flowchart", "state", "mindmap", "block", "architecture", "kanban"],
            "node_ordinal_palette": true,
        })];
        if self.dark_mode {
            // Merman draws the icon of an architecture service in black or
            // white, whichever suits its card. On a card as light as a dark
            // theme's accents that is black, darker than the diagram around it.
            let cards = self.accents.map(|accent| {
                self.background
                    .blend(accent.opacity(ARCHITECTURE_CARD_TINT))
            });
            overrides.push(serde_json::json!({
                "families": ["architecture"],
                "data": { "ink": self.accents, "fill": cards, "fill_ink": "auto" },
            }));
        }

        let document = serde_json::json!({
            "schema_version": 2,
            "seed": {
                "canvas": self.background,
                "surface": self.surface,
                "ink": self.text,
                "accent": self.accents[0],
                "warn": self.warning,
                "danger": self.error,
            },
            "roles": {
                "surface.node": self.surface,
                "surface.container": self.container,
                "stroke.border": self.border,
                "text.primary": self.text,
            },
            "typography": {
                "sans": fonts,
                "code_family": "sans",
                // Preserve Zed's label size and heading weight; Theme v2 defaults to 14px and 600.
                "base_size_px": 16,
                "title_weight": 700,
            },
            "form": { "edge_label_bg": "canvas" },
            "appearances": {
                (appearance.as_str()): {
                    "data": { "ink": self.accents, "fill": self.accents, "fill_ink": "auto" },
                },
            },
            "overrides": overrides,
        });
        let theme = ThemeCompiler::new()
            // Keep the editor's series fills, but let Merman adjust low-contrast strokes.
            // For example, Ayu Light's yellow is only 1.89:1 against its canvas.
            .with_auto_fix_contrast(true)
            .compile(&serde_json::from_value(document)?, Some(appearance))?;
        Ok(ThemeSelection::compiled(theme))
    }
}

/// Light editor palette for renderer tests.
#[cfg(any(test, feature = "test-support"))]
impl Default for MermaidTheme {
    fn default() -> Self {
        use gpui::rgb;
        Self {
            dark_mode: false,
            font_family: "IBM Plex Sans".to_string(),
            background: rgb(0xffffff).into(),
            surface: rgb(0xf8fafc).into(),
            container: rgb(0xf1f5f9).into(),
            border: rgb(0x94a3b8).into(),
            text: rgb(0x0f172a).into(),
            warning: rgb(0xb45309).into(),
            error: rgb(0xdc2626).into(),
            accents: [
                0x2563eb, 0x7c3aed, 0x0891b2, 0xb45309, 0x059669, 0xdb2777, 0x475569, 0xdc2626,
            ]
            .map(|color| rgb(color).into()),
        }
    }
}

/// Where a diagram's nodes and edge labels ended up in the rendered SVG.
///
/// All rectangles are `[x, y, width, height]` in the SVG's `viewBox`
/// coordinate system, with every enclosing `transform` already folded in, so a
/// consumer only has to map from displayed pixels into `viewBox` units to
/// hit-test the diagram. Flowcharts, ER, state, class and sequence diagrams,
/// pie charts and gantt charts are mapped; every other diagram kind yields an
/// empty geometry.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DiagramGeometry {
    /// The SVG's `viewBox`: `[min-x, min-y, width, height]`.
    pub view_box: [f32; 4],
    pub nodes: Vec<NodeGeometry>,
    pub edges: Vec<EdgeGeometry>,
    /// Labels that belong to neither a node nor an edge.
    pub labels: Vec<LabelGeometry>,
}

impl DiagramGeometry {
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty() && self.edges.is_empty() && self.labels.is_empty()
    }
}

/// A label drawn on its own rather than as a node's or an edge's.
#[derive(Debug, Clone, PartialEq)]
pub struct LabelGeometry {
    pub item: LabelItem,
    /// The label as rendered, with each line on its own line.
    pub label: String,
    /// The label's box, in `viewBox` coordinates. Where merman only gives the
    /// point a text is anchored at, the width is estimated from the text.
    pub rect: [f32; 4],
}

/// What a [`LabelGeometry`] is the label of, in terms the source can be
/// searched with.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LabelItem {
    /// A pie chart's or a gantt chart's title.
    Title,
    /// The `index`-th slice of a pie chart's legend. merman keeps only the
    /// first of several slices with the same label, so this counts distinct
    /// labels in source order.
    PieSlice { index: usize },
    /// A gantt chart's section, by the name it is drawn with (each line of a
    /// `<br>`-split name on its own line). merman draws every section of the
    /// same name as one.
    GanttSection { name: String },
    /// A gantt chart's task, by its id: the one the source gives it, or the
    /// `task{n}` merman numbers the others with.
    GanttTask { task_id: String },
    /// The `index`-th attribute of an ER entity, counting every attribute
    /// block the entity is given in source order.
    ErAttribute { entity: String, index: usize },
}

#[derive(Debug, Clone, PartialEq)]
pub struct NodeGeometry {
    /// The node's id as written in the mermaid source (a flowchart node id, an
    /// ER entity name, a state id, a class name or a sequence participant id),
    /// with the prefix and the `-{n}` suffix that merman adds in the SVG
    /// stripped off. A sequence diagram draws each participant twice, so two
    /// nodes share its id there.
    pub node_id: String,
    /// The label as rendered, with each line of a multi-line label on its own
    /// line. Empty when the node has no label of its own, and when the one it
    /// has could not be told apart from another element's.
    pub label: String,
    /// The node's shape, in `viewBox` coordinates.
    pub rect: [f32; 4],
}

#[derive(Debug, Clone, PartialEq)]
pub struct EdgeGeometry {
    /// merman's own edge id: `L_{from}_{to}_{n}` for a flowchart,
    /// `id_{from}_{to}_{n}` for an ER relationship or a class relation,
    /// `edge{n}` for a state transition, `i{n}` for a sequence diagram's
    /// message or note.
    pub edge_id: String,
    /// The id of the node the edge leaves, empty for the kinds whose SVG does
    /// not name it (state diagrams, which number their transitions instead,
    /// and sequence diagrams, whose messages and notes are numbered too).
    pub from: String,
    /// The id of the node the edge enters, empty under the same condition as
    /// [`Self::from`].
    pub to: String,
    /// Which edge this is among those sharing the same `from` and `to`, in
    /// source order.
    pub occurrence: usize,
    /// Which connection this is among all of the diagram's, counting the
    /// statements that wrote them in document order, for the kinds that
    /// identify an edge by position rather than by its ends. `None` whenever
    /// `from` and `to` are the identity instead.
    pub statement_index: Option<usize>,
    /// The label as rendered, or `None` for an unlabelled edge.
    pub label: Option<String>,
    /// The label's background box, in `viewBox` coordinates.
    pub label_rect: Option<[f32; 4]>,
}

/// See the [module-level docs][crate] for more info.
#[ztracing::instrument(skip_all)]
pub fn render_to_svg(
    source: &str,
    theme: &MermaidTheme,
    svg_renderer: &SvgRenderer,
) -> Result<String> {
    render_to_svg_with_geometry(source, theme, svg_renderer).map(|(svg, _)| svg)
}

/// Threads whose name starts with `recoverable-panic:` are ones whose panics
/// the caller catches, so the crash handler (`crashes::panic_hook`) logs them
/// instead of terminating Zed.
const MERMAN_THREAD_NAME: &str = "recoverable-panic:mermaid";

/// merman recurses over nested groups and subgraphs; the default thread stack
/// overflows on a few thousand levels, and a stack overflow cannot be caught.
const MERMAN_THREAD_STACK_SIZE: usize = 64 * 1024 * 1024;

/// Renders like [`render_to_svg`], additionally reporting where the diagram's
/// nodes and edge labels ended up, so a caller can map a click on the raster
/// back to the mermaid source.
#[ztracing::instrument(skip_all)]
pub fn render_to_svg_with_geometry(
    source: &str,
    theme: &MermaidTheme,
    svg_renderer: &SvgRenderer,
) -> Result<(String, DiagramGeometry)> {
    // merman panics on some incomplete input (for example a C4 boundary whose
    // arguments are still being typed), and the preview renders after every
    // keystroke. A panic on a background executor thread would take Zed down.
    let source = source.to_string();
    let theme = theme.clone();
    let svg_renderer = svg_renderer.clone();
    run_merman_isolated("rendering", move || {
        let svg = render::render_mermaid(&source, &theme, &svg_renderer)?;
        postprocess::postprocess(&svg, &theme, &svg_renderer)
    })
}

/// `svg` with every label `merman` draws once in `<defs>` copied to the
/// `<use>` that places it, the way `merman` 0.8 drew labels in place, so that
/// a test can read a label where it is drawn. The nested `<svg>` of a label
/// becomes a `<g>`: it sits at its origin and its `viewBox` matches its size.
#[cfg(test)]
pub(crate) fn inline_label_uses(svg: &str) -> String {
    const DEFINITION_START: &str = "<g id=\"";
    let mut definitions = Vec::new();
    let mut without_definitions = String::with_capacity(svg.len());
    let mut rest = svg;
    while let Some(start) = rest.find(DEFINITION_START) {
        let after_start = &rest[start + DEFINITION_START.len()..];
        let id = after_start.split('"').next().unwrap_or_default();
        let content_start = after_start.find('>').map(|index| index + 1);
        let content_end = after_start.find("</g>");
        let (true, Some(content_start), Some(content_end)) = (
            id.contains("-foreignobject-label-"),
            content_start,
            content_end,
        ) else {
            without_definitions.push_str(&rest[..start + DEFINITION_START.len()]);
            rest = after_start;
            continue;
        };
        let content = after_start[content_start..content_end]
            .replace("<svg ", "<g ")
            .replace("</svg>", "</g>");
        definitions.push((id.to_string(), content));
        without_definitions.push_str(&rest[..start]);
        rest = &after_start[content_end + "</g>".len()..];
    }
    without_definitions.push_str(rest);

    let mut inlined = String::with_capacity(without_definitions.len());
    let mut rest = without_definitions.as_str();
    while let Some(start) = rest.find("<use ") {
        let Some(length) = rest[start..].find("/>") else {
            break;
        };
        let tag = &rest[start..start + length];
        let attribute = |name: &str| {
            tag.split(&format!(" {name}=\""))
                .nth(1)
                .and_then(|value| value.split('"').next())
        };
        let content = attribute("href")
            .and_then(|href| href.strip_prefix('#'))
            .and_then(|id| definitions.iter().find(|(known, _)| known == id));
        inlined.push_str(&rest[..start]);
        match content {
            Some((_, content)) => {
                let x = attribute("x").unwrap_or("0");
                let y = attribute("y").unwrap_or("0");
                inlined.push_str(&format!(
                    "<g transform=\"translate({x},{y})\">{content}</g>"
                ));
            }
            None => inlined.push_str(&rest[start..start + length + 2]),
        }
        rest = &rest[start + length + 2..];
    }
    inlined.push_str(rest);
    inlined
}

/// A renderer with the same bundled fonts as the diagram fixtures, for tests
/// that have no `App` to take one from, or whose `App` has a text system that
/// loads no fonts. It is shared because each text system reads the platform's
/// fonts again.
#[cfg(feature = "test-support")]
pub fn test_svg_renderer() -> &'static SvgRenderer {
    use std::sync::{Arc, LazyLock};

    static SVG_RENDERER: LazyLock<SvgRenderer> = LazyLock::new(|| {
        let text_system = Arc::new(gpui::TextSystem::new(gpui_platform::current_text_system()));
        text_system
            .add_fonts(vec![
                include_bytes!("../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf")
                    .as_slice()
                    .into(),
                include_bytes!("../../../assets/fonts/ibm-plex-sans/IBMPlexSans-SemiBold.ttf")
                    .as_slice()
                    .into(),
            ])
            .expect("failed to register diagram fonts");
        SvgRenderer::new(Arc::new(()), text_system)
    });
    &SVG_RENDERER
}

#[cfg(test)]
fn svg_renderer() -> SvgRenderer {
    test_svg_renderer().clone()
}

/// Parses `source` into merman's render model for the structured editor.
///
/// The editor's models parse when "Mermaid 図を編集" is chosen, on the main
/// thread, and merman's parsers panic or loop on some input the preview
/// already refuses, so the parse runs behind the same checks and on the same
/// kind of thread as a render.
pub(crate) fn parse_for_render_model(source: &str) -> Result<Option<merman::ParsedDiagramRender>> {
    let source = source.to_string();
    run_merman_isolated("parsing", move || {
        preflight::check_before_parse(&source)?;
        merman::MermaidEngine::new()
            .parse_diagram_for_render_model_sync(&source, merman::ParseOptions::strict())
            .map_err(|error| anyhow!("{error}"))
    })
}

/// Runs `work` on its own thread so that a panic inside merman ends at `join`
/// as an error.
fn run_merman_isolated<T: Send + 'static>(
    activity: &str,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let merman_thread = std::thread::Builder::new()
        .name(MERMAN_THREAD_NAME.to_string())
        .stack_size(MERMAN_THREAD_STACK_SIZE)
        .spawn(work)
        .context("failed to start the mermaid thread")?;
    match merman_thread.join() {
        Ok(result) => result,
        Err(payload) => {
            let message = payload
                .downcast_ref::<&str>()
                .map(|message| message.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            Err(anyhow!("merman panicked while {activity}: {message}"))
        }
    }
}

/// Where `merman`'s own examples of `kind` are (`fixtures/<kind>` in the
/// checkout Cargo made of the revision `Cargo.lock` pins). `None`, with the
/// reason printed, where there is no such checkout (a vendored build, another
/// `CARGO_HOME`), so that the tests going over them are skipped there rather
/// than failed.
#[cfg(test)]
pub(crate) fn merman_fixture_directory(kind: &str) -> Option<std::path::PathBuf> {
    use std::path::{Path, PathBuf};

    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let Ok(lock) = std::fs::read_to_string(manifest.join("../../Cargo.lock")) else {
        eprintln!("skipping merman's {kind} examples: the workspace has no Cargo.lock");
        return None;
    };
    let Some(revision) = lock
        .lines()
        .find_map(|line| {
            line.strip_prefix("source = \"git+https://github.com/zed-industries/merman")?
                .split('#')
                .nth(1)
        })
        .and_then(|revision| revision.get(..7))
    else {
        eprintln!("skipping merman's {kind} examples: Cargo.lock pins no merman revision");
        return None;
    };
    let Some(cargo_home) = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(|home| PathBuf::from(home).join(".cargo"))
        })
    else {
        eprintln!("skipping merman's {kind} examples: no CARGO_HOME and no home directory");
        return None;
    };
    let checkouts = cargo_home.join("git").join("checkouts");
    let found = std::fs::read_dir(&checkouts)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("merman-"))
        .map(|entry| entry.path().join(revision).join("fixtures").join(kind))
        .find(|path| path.is_dir());
    if found.is_none() {
        eprintln!(
            "skipping merman's {kind} examples: no checkout of merman {revision} under {checkouts:?}"
        );
    }
    found
}

/// The `.mmd` examples in [`merman_fixture_directory`], sorted by path, or
/// nothing where that directory is not on this machine.
#[cfg(test)]
pub(crate) fn merman_fixtures(kind: &str) -> Vec<(std::path::PathBuf, String)> {
    let Some(directory) = merman_fixture_directory(kind) else {
        return Vec::new();
    };
    let mut fixtures = std::fs::read_dir(&directory)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|extension| extension == "mmd"))
        .filter_map(|path| {
            let source = std::fs::read_to_string(&path).ok()?;
            Some((path, source))
        })
        .collect::<Vec<_>>();
    fixtures.sort();
    fixtures
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn parse_svg(svg: &str) -> usvg::Tree {
        // usvg drops text nodes when it cannot resolve a font. CI need not have
        // the font requested by the test theme installed system-wide.
        let mut db = usvg::fontdb::Database::new();
        db.load_font_data(
            include_bytes!("../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf").to_vec(),
        );
        db.load_font_data(
            include_bytes!("../../../assets/fonts/ibm-plex-sans/IBMPlexSans-SemiBold.ttf").to_vec(),
        );
        db.set_sans_serif_family("IBM Plex Sans");
        let font_resolver = usvg::FontdbResolver::new(move || db);
        let resolvers = usvg::Resolvers {
            font: &font_resolver,
            ..usvg::Resolvers::default()
        };
        usvg::Tree::from_str(svg, &usvg::Options::default(), &resolvers)
            .expect("SVG parsing failed")
    }

    #[test]
    fn mermaid_diagram_with_mixed_weight_combining_marks_does_not_panic() {
        let zalgo = "Ne\u{0301}\u{0302}\u{0303}\u{0304}\u{0306}\u{0307}\u{0308}\u{030a}d";
        let source = format!("flowchart TD\n  A[\"**{zalgo}** {zalgo}\"]");
        let svg = render_to_svg(&source, &MermaidTheme::default(), &svg_renderer())
            .expect("mermaid diagram should render to SVG");
        parse_svg(&svg);
    }

    /// The preview leaves it to `merman` to recognize a diagram, so a header
    /// `merman` stopped accepting would only show up as an error in its place.
    #[test]
    fn every_spelling_of_a_header_renders() {
        for source in [
            "classDiagram-v2\n    A --> B",
            "requirementDiagram\n    requirement t {\n        id: 1\n    }",
            "requirementdiagram\n    requirement t {\n        id: 1\n    }",
            "ishikawa\n    A\n        B",
            "Ishikawa\n    A\n        B",
            "ISHIKAWA-BETA\n    A\n        B",
            "architecture-beta\n    service a(server)[A]",
            "treeView-beta\n    \"A\"",
            "eventmodeling\n    tf 01 ui A",
            "venn-beta\n    set A",
            "C4Deployment\n    Node(a, \"A\") {\n        Container(b, \"B\")\n    }",
        ] {
            if let Err(error) = render_to_svg(source, &MermaidTheme::default(), &svg_renderer()) {
                panic!("{source} should render: {error:#}");
            }
        }
    }

    #[test]
    fn kinds_that_are_not_compiled_in_fail_without_a_panic() {
        for source in [
            "zenuml\n    A->B: x",
            "info",
            "swimlane-beta\n    a",
            "railroad-beta\n    a",
            "cynefin-beta\n    a",
            "wardley-beta\n    a",
            "usecase-beta\n    a",
            "agentflow-beta\n    a",
        ] {
            let error = render_to_svg(source, &MermaidTheme::default(), &svg_renderer())
                .expect_err("the kind should not be drawn");
            assert!(
                format!("{error:#}").contains("Unsupported diagram type"),
                "{source}: {error:#}"
            );
            assert!(parse_for_render_model(source).is_err(), "{source}");
        }
    }

    /// An ER diagram whose attribute-block tokens begin with a multibyte
    /// UTF-8 character (e.g. CJK type/field names) must not panic while the
    /// lexer probes for the two-character `PK`/`FK`/`UK` keys.
    #[test]
    fn er_multibyte_attribute_does_not_crash() {
        let source = "erDiagram\n顧客 {\n  文字列 名前\n}";
        let _ = render_to_svg(source, &MermaidTheme::default(), &svg_renderer());
    }

    /// A flowchart with mutually nested subgraphs (`A` contains `B` and `B`
    /// contains `A`) is an invalid containment cycle. Rendering it must return
    /// gracefully rather than overflowing the stack and aborting the process.
    #[test]
    fn cyclic_subgraphs_do_not_crash() {
        let source = "flowchart TD\n  subgraph A\n    B\n  end\n  subgraph B\n    A\n  end";
        let result = render_to_svg(source, &MermaidTheme::default(), &svg_renderer());
        if let Err(err) = result {
            let message = format!("{err:#}");
            assert!(
                message.contains("cycle"),
                "expected a cycle-related error, got: {message}"
            );
        }
    }

    /// Opens `source` in the structured editor's model on a separate thread,
    /// so that a regression shows up as a failed test rather than a test run
    /// that aborts or never finishes.
    fn open_in_editor_within_time_limit(source: &str) -> Result<()> {
        let (sender, receiver) = std::sync::mpsc::channel();
        let source = source.to_string();
        std::thread::spawn(move || {
            sender
                .send(crate::mermaid_model::parse_document(&source).map(|_| ()))
                .ok();
        });
        receiver
            .recv_timeout(std::time::Duration::from_secs(20))
            .unwrap_or_else(|_| panic!("opening did not finish (or panicked)"))
    }

    /// merman 0.7 panicked on a half-typed C4 boundary, which this test fed
    /// it; 0.8 refuses that input with a parse error instead, and no input
    /// found so far makes it panic. The isolation is what keeps a future panic
    /// from taking Zed down, so it is exercised directly.
    #[test]
    fn a_merman_panic_becomes_an_error() {
        let message = format!(
            "{:#}",
            run_merman_isolated::<()>("parsing", || panic!("a merman bug"))
                .expect_err("a panic on the merman thread")
        );
        assert_eq!(message, "merman panicked while parsing: a merman bug");
        let message = format!(
            "{:#}",
            run_merman_isolated::<()>("rendering", || panic!("{}", "formatted".to_string()))
                .expect_err("a panic on the merman thread")
        );
        assert_eq!(message, "merman panicked while rendering: formatted");
        // The input 0.7 panicked on is a parse error now, and merman is
        // called again after a panic.
        let message = format!(
            "{:#}",
            parse_for_render_model("C4Context\nSystem_Boundary(b) {\n}")
                .expect_err("an empty boundary")
        );
        assert!(
            message.contains("C4 boundary must contain"),
            "got: {message}"
        );
        assert!(
            parse_for_render_model("C4Context\nSystem_Boundary(b, \"x\") {\n  Person(p, \"P\")\n}")
                .is_ok()
        );
    }

    #[test]
    fn opening_input_that_breaks_merman_is_refused_without_crashing() {
        // merman 0.8 draws the two xychart ranges 0.7 never finished with, and
        // the model refuses the one written with a comment on the axis line.
        for source in [
            "C4Context\nSystem_Boundary(b) {\n}",
            "C4Container\nEnterprise_Boundary() {\n  Container(c1, \"C1\")\n}",
            "xychart-beta\nx-axis 5 --> 5 %% c\n\nbar [1, 2]",
            "block-beta\na space:999999999 b",
        ] {
            assert!(
                open_in_editor_within_time_limit(source).is_err(),
                "should not open:\n{source}"
            );
        }
        // Only merman's layout fails on these, and the editor does not lay
        // out, so whether they open is up to each kind's model.
        for source in [
            "C4Context\nBoundary() {\n}",
            "C4Context\nBoundary(b1, \"a\") {\n  Boundary(b1, \"b\") {\n  }\n}",
            "block-beta\ncolumns 0\na b",
            "radar-beta\naxis a, b, c\ncurve x{1, 2, 3}\nticks 999999999",
        ] {
            if let Err(error) = open_in_editor_within_time_limit(source) {
                eprintln!("refused {source:?}: {error:#}");
            }
        }
        assert!(
            open_in_editor_within_time_limit(
                "C4Context\nSystem_Boundary(b, \"x\") {\n  Person(p, \"P\")\n}"
            )
            .is_ok()
        );
    }
}

#[cfg(test)]
mod geometry_tests {
    use super::*;

    fn geometry_of(source: &str) -> DiagramGeometry {
        let (_, geometry) = render_to_svg_with_geometry(
            source,
            &MermaidTheme::default(),
            crate::test_svg_renderer(),
        )
        .expect("mermaid diagram should render to SVG");
        geometry
    }

    fn contains(outer: [f32; 4], inner: [f32; 4]) -> bool {
        inner[0] >= outer[0] - 0.5
            && inner[1] >= outer[1] - 0.5
            && inner[0] + inner[2] <= outer[0] + outer[2] + 0.5
            && inner[1] + inner[3] <= outer[1] + outer[3] + 0.5
    }

    fn overlaps(a: [f32; 4], b: [f32; 4]) -> bool {
        a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
    }

    fn node<'a>(geometry: &'a DiagramGeometry, node_id: &str) -> &'a NodeGeometry {
        geometry
            .nodes
            .iter()
            .find(|node| node.node_id == node_id)
            .unwrap_or_else(|| panic!("node {node_id} should be mapped in {:?}", geometry.nodes))
    }

    /// The node boxes must be absolute `viewBox` coordinates: in a
    /// left-to-right flowchart each node sits strictly to the right of its
    /// predecessor, which only holds if every enclosing `transform` was folded
    /// in. Forgetting the outer translate would pile every node onto the same
    /// local origin instead.
    #[test]
    fn node_boxes_are_absolute_view_box_coordinates() {
        let geometry = geometry_of("flowchart LR\n  A[one] --> B[two] --> C[three]");
        assert_eq!(
            geometry
                .nodes
                .iter()
                .map(|node| node.node_id.as_str())
                .collect::<Vec<_>>(),
            vec!["A", "B", "C"]
        );
        let [a, b, c] = ["A", "B", "C"].map(|id| node(&geometry, id).rect);
        assert!(a[0] + a[2] <= b[0], "{a:?} should end before {b:?}");
        assert!(b[0] + b[2] <= c[0], "{b:?} should end before {c:?}");
        for rect in [a, b, c] {
            assert!(
                rect[2] > 0.0 && rect[3] > 0.0,
                "{rect:?} should have a size"
            );
            assert!(
                contains(geometry.view_box, rect),
                "{rect:?} should be inside {:?}",
                geometry.view_box
            );
        }

        let vertical = geometry_of("flowchart TD\n  A[one] --> B[two]");
        let top = node(&vertical, "A").rect;
        let bottom = node(&vertical, "B").rect;
        assert!(
            top[1] + top[3] <= bottom[1],
            "{top:?} should end above {bottom:?}"
        );
    }

    /// Labels, subgraphs and edge labels of a realistic Japanese diagram.
    #[test]
    fn geometry_maps_labels_subgraphs_and_edge_labels() {
        let geometry = geometry_of(
            "flowchart TD\n  A[開始] --> B{判定}\n  B -->|はい| C[処理]\n  B -- いいえ --> D((終了))\n  subgraph S[グループ]\n    C\n  end",
        );

        assert_eq!(node(&geometry, "A").label, "\u{958b}\u{59cb}");
        assert_eq!(node(&geometry, "B").label, "\u{5224}\u{5b9a}");
        assert_eq!(node(&geometry, "C").label, "\u{51e6}\u{7406}");
        assert_eq!(node(&geometry, "D").label, "\u{7d42}\u{4e86}");
        // The subgraph is a cluster, not a node, and must not be mapped.
        assert!(geometry.nodes.iter().all(|node| node.node_id != "S"));

        for (index, first) in geometry.nodes.iter().enumerate() {
            for second in &geometry.nodes[index + 1..] {
                assert!(
                    !overlaps(first.rect, second.rect),
                    "{} {:?} overlaps {} {:?}",
                    first.node_id,
                    first.rect,
                    second.node_id,
                    second.rect
                );
            }
        }

        let edges: Vec<_> = geometry
            .edges
            .iter()
            .map(|edge| (edge.from.as_str(), edge.to.as_str(), edge.label.as_deref()))
            .collect();
        assert_eq!(
            edges,
            vec![
                ("A", "B", None),
                ("B", "C", Some("\u{306f}\u{3044}")),
                ("B", "D", Some("\u{3044}\u{3044}\u{3048}")),
            ]
        );

        for edge in &geometry.edges {
            match (&edge.label, edge.label_rect) {
                (Some(_), Some(rect)) => {
                    assert!(
                        rect[2] > 0.0 && rect[3] > 0.0,
                        "{rect:?} should have a size"
                    );
                    assert!(
                        contains(geometry.view_box, rect),
                        "{rect:?} should be inside {:?}",
                        geometry.view_box
                    );
                    // `center_edge_labels` exists so labels do not end up under
                    // a node; a label box that does is a rendered diagram whose
                    // text the user cannot see, let alone click.
                    for node in &geometry.nodes {
                        assert!(
                            !overlaps(rect, node.rect),
                            "edge label {rect:?} overlaps node {} {:?}",
                            node.node_id,
                            node.rect
                        );
                    }
                }
                (None, None) => {}
                other => panic!("label and label_rect should agree, got {other:?}"),
            }
        }
    }

    /// Every flowchart node shape merman can draw has to yield a usable box,
    /// including the ones it emits as `<path>` rather than a plain rectangle.
    #[test]
    fn every_node_shape_yields_a_box() {
        let geometry = geometry_of(
            "flowchart LR\n  A[rect] --> B(round)\n  B --> C([stadium])\n  C --> D[[subroutine]]\n  D --> E[(cylinder)]\n  E --> F((circle))\n  F --> G>asym]\n  G --> H{rhombus}\n  H --> I{{hexagon}}\n  I --> J[/para/]\n  J --> K[\\para2\\]\n  K --> L(((double)))\n  L -->|lbl| M@{ shape: rect, label: \"meta\" }",
        );
        let expected = [
            ("A", "rect"),
            ("B", "round"),
            ("C", "stadium"),
            ("D", "subroutine"),
            ("E", "cylinder"),
            ("F", "circle"),
            ("G", "asym"),
            ("H", "rhombus"),
            ("I", "hexagon"),
            ("J", "para"),
            ("K", "para2"),
            ("L", "double"),
            ("M", "meta"),
        ];
        for (node_id, label) in expected {
            let node = node(&geometry, node_id);
            assert_eq!(node.label, label);
            assert!(
                node.rect[2] > 1.0 && node.rect[3] > 1.0,
                "{node_id} {:?} should have a size",
                node.rect
            );
            assert!(
                contains(geometry.view_box, node.rect),
                "{node_id} {:?} should be inside {:?}",
                node.rect,
                geometry.view_box
            );
        }
        assert_eq!(geometry.nodes.len(), expected.len());
    }

    /// The ids the geometry is keyed by have to survive the passes that run
    /// after it is collected, so that a merman release that renames or drops
    /// them turns this test red rather than silently breaking hit testing.
    #[test]
    fn collected_ids_survive_the_remaining_passes() {
        let (svg, geometry) = render_to_svg_with_geometry(
            "flowchart TD\n  A[one] -->|yes| B[two]",
            &MermaidTheme::default(),
            crate::test_svg_renderer(),
        )
        .expect("mermaid diagram should render to SVG");

        assert!(!geometry.nodes.is_empty());
        for node in &geometry.nodes {
            assert!(
                svg.contains(&format!("data-id=\"{}\" data-et=\"node\"", node.node_id)),
                "node id {} should still be in the rendered SVG",
                node.node_id
            );
        }
        for edge in &geometry.edges {
            assert!(
                svg.contains(&format!("data-id=\"{}\"", edge.edge_id)),
                "edge id {} should still be in the rendered SVG",
                edge.edge_id
            );
        }
    }

    /// Edge ids embed the node ids, which may themselves contain underscores.
    #[test]
    fn edge_endpoints_survive_underscores_in_node_ids() {
        let geometry = geometry_of("flowchart TD\n  step_one[one] --> step_two[two]");
        let edge = geometry.edges.first().expect("one edge");
        assert_eq!(edge.from, "step_one");
        assert_eq!(edge.to, "step_two");
        assert_eq!(edge.occurrence, 0);
    }

    /// Parallel edges between the same pair are told apart by their position in
    /// document order, which is the order they were written in. merman's own id
    /// suffix is not that position: it counts every edge in the diagram, so the
    /// second `A --> B` of two comes out as `L_A_B_2`.
    #[test]
    fn parallel_edges_are_numbered() {
        let geometry = geometry_of("flowchart TD\n  A -->|first| B\n  A -->|second| B");
        let occurrences: Vec<_> = geometry
            .edges
            .iter()
            .map(|edge| (edge.occurrence, edge.label.as_deref()))
            .collect();
        assert_eq!(occurrences, vec![(0, Some("first")), (1, Some("second"))]);
    }

    /// An ER diagram names both ends of a relationship in the edge's id, using
    /// the entities' element ids, which carry an index of their own and may
    /// hold any character an entity name may — including the `_` the id is
    /// split on.
    #[test]
    fn er_entities_and_relationships_are_mapped() {
        let geometry = geometry_of(concat!(
            "erDiagram\n",
            "  \u{9867}\u{5ba2} ||--o{ \u{6ce8}\u{6587} : \"\u{6ce8}\u{6587}\u{3059}\u{308b}\"\n",
            "  \u{9867}\u{5ba2}[\u{304a}\u{5ba2}\u{69d8}] {\n",
            "    string \u{540d}\u{524d}\n",
            "  }\n",
        ));
        // The entity's box is the whole table, attributes included, and its
        // label is the alias rather than the name the source keys it by.
        let entity = node(&geometry, "\u{9867}\u{5ba2}");
        assert_eq!(entity.label, "\u{304a}\u{5ba2}\u{69d8}");
        assert!(
            contains(geometry.view_box, entity.rect),
            "{:?} should be inside {:?}",
            entity.rect,
            geometry.view_box
        );
        let plain = node(&geometry, "\u{6ce8}\u{6587}");
        assert_eq!(plain.label, "\u{6ce8}\u{6587}");
        assert!(!overlaps(entity.rect, plain.rect));

        let relationship = geometry.edges.first().expect("one relationship");
        assert_eq!(relationship.from, "\u{9867}\u{5ba2}");
        assert_eq!(relationship.to, "\u{6ce8}\u{6587}");
        assert_eq!(relationship.occurrence, 0);
        assert_eq!(relationship.statement_index, None);
        assert_eq!(
            relationship.label.as_deref(),
            Some("\u{6ce8}\u{6587}\u{3059}\u{308b}")
        );
        assert!(
            relationship
                .label_rect
                .is_some_and(|rect| rect[2] > 0.0 && rect[3] > 0.0)
        );

        let underscored = geometry_of("erDiagram\n  A_1 ||--o{ B : x\n  A_1 ||--o{ B : y\n");
        let pairs: Vec<_> = underscored
            .edges
            .iter()
            .map(|edge| {
                (
                    edge.from.as_str(),
                    edge.to.as_str(),
                    edge.occurrence,
                    edge.label.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            pairs,
            vec![("A_1", "B", 0, Some("x")), ("A_1", "B", 1, Some("y"))]
        );
    }

    /// A state diagram's SVG does not name a transition's ends at all: it
    /// numbers the transitions in the order the statements were written, and a
    /// composite state's body is written where the composite stands. Getting
    /// that order wrong would rewrite a different transition's label than the
    /// one that was double-clicked.
    #[test]
    fn state_states_and_transitions_are_mapped() {
        let geometry = geometry_of(concat!(
            "stateDiagram-v2\n",
            "  [*] --> \u{5f85}\u{6a5f}\n",
            "  \u{5f85}\u{6a5f} --> \u{5b9f}\u{884c} : \u{958b}\u{59cb}\n",
            "  state \u{8907}\u{5408} {\n",
            "    a --> b : go\n",
            "  }\n",
            "  \u{5b9f}\u{884c} --> [*]\n",
            "  note right of \u{5f85}\u{6a5f} : \u{6700}\u{521d}\u{306e}\u{72b6}\u{614b}\n",
        ));
        // A note's box, and the start and end markers, are nodes in the SVG
        // too, but no statement declares them as states, so they are not
        // offered for editing.
        let mut ids: Vec<&str> = geometry
            .nodes
            .iter()
            .map(|node| node.node_id.as_str())
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, vec!["a", "b", "\u{5b9f}\u{884c}", "\u{5f85}\u{6a5f}"]);
        assert_eq!(
            node(&geometry, "\u{5f85}\u{6a5f}").label,
            "\u{5f85}\u{6a5f}"
        );
        for node in &geometry.nodes {
            assert!(
                contains(geometry.view_box, node.rect),
                "{} {:?} should be inside {:?}",
                node.node_id,
                node.rect,
                geometry.view_box
            );
        }

        let mut transitions: Vec<_> = geometry
            .edges
            .iter()
            .map(|edge| {
                (
                    edge.statement_index.expect("a numbered transition"),
                    edge.label.as_deref(),
                )
            })
            .collect();
        transitions.sort_by_key(|(index, _)| *index);
        assert_eq!(
            transitions,
            vec![
                (0, None),
                (1, Some("\u{958b}\u{59cb}")),
                (2, Some("go")),
                (3, None)
            ],
            "the composite's transition is the third statement, not the last"
        );
        // Every labelled transition has a box to hit-test, even though merman
        // draws a state diagram's edge labels outside the group that names them.
        for edge in &geometry.edges {
            assert_eq!(
                edge.label.is_some(),
                edge.label_rect.is_some(),
                "{:?} has a label without a box, or the other way round",
                edge.edge_id
            );
            assert_eq!((&edge.from[..], &edge.to[..]), ("", ""));
        }
    }

    /// A wrapped label is drawn as one fallback `<text>` per line around the
    /// point it was laid out at; its lines are read in order, one per line,
    /// and an edge label still finds its edge.
    #[test]
    fn a_wrapped_label_is_read_line_by_line() {
        let label = "長い日本語のラベルがノードの箱からはみ出さないかを確かめる";
        let geometry = geometry_of(&format!("flowchart TD\n  A -->|{label}| B[{label}]"));
        let node_label = node(&geometry, "B").label.clone();
        assert!(node_label.lines().count() > 1, "{node_label:?}");
        assert_eq!(node_label.replace('\n', ""), label);
        let edge_label = geometry
            .edges
            .first()
            .and_then(|edge| edge.label.clone())
            .expect("the edge label should be found");
        assert!(edge_label.lines().count() > 1, "{edge_label:?}");
        assert_eq!(edge_label.replace('\n', ""), label);
    }

    /// A described state is drawn with its description, while its id keeps
    /// keying it.
    #[test]
    fn a_state_description_is_the_label() {
        let geometry = geometry_of(concat!(
            "stateDiagram-v2\n",
            "  state \"\u{8aac}\u{660e}\" as s1\n",
            "  [*] --> s1\n",
            "  s1 --> s2 : go\n",
        ));
        assert_eq!(node(&geometry, "s1").label, "\u{8aac}\u{660e}");
        assert_eq!(node(&geometry, "s2").label, "s2");
    }

    /// Only the kinds whose ids and source syntax the editing UI can follow are
    /// mapped. The others still render, they just come back without geometry
    /// rather than with boxes that cannot be rewritten.
    #[test]
    fn other_diagram_kinds_have_no_geometry() {
        let mut rendered = 0;
        for source in [
            "mindmap\n  root\n    child",
            "journey\n  title A\n  section S\n    Task: 5: Me",
            "timeline\n  title A\n  2024 : event",
            "gitGraph\n  commit\n  branch dev\n  commit",
        ] {
            // A diagram kind merman cannot render at all is not this test's
            // concern, but enough of them have to actually render for the
            // assertion below to mean anything.
            let Ok((_, geometry)) = render_to_svg_with_geometry(
                source,
                &MermaidTheme::default(),
                crate::test_svg_renderer(),
            ) else {
                continue;
            };
            rendered += 1;
            assert!(
                geometry.is_empty(),
                "{source} should have no geometry, got {geometry:?}"
            );
        }
        assert!(rendered >= 3, "only {rendered} of the diagrams rendered");
    }
}
