use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context as _, Result, anyhow};
use gpui::{SvgRenderer, SvgTextFont};
use merman::svg::{
    DeterministicTextMeasurer, MeasurementProfileId, TextMeasurementPolicy, TextMeasurementProfile,
    TextMeasurementProfileIdentity, TextStyle,
};

use crate::MermaidTheme;

pub(super) fn render_mermaid(
    source: &str,
    theme: &MermaidTheme,
    svg_renderer: &SvgRenderer,
) -> Result<String> {
    crate::preflight::check_before_render(source)?;

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let diagram_id = format!("merman-{id}");

    let control = merman::OperationControl::new();
    let renderer = merman::Renderer::new().with_presentation_engine(
        merman::MermaidEngine::new().with_site_config(to_merman_config(theme)?),
    );
    let label_measurer = Arc::new(LabelMeasurer {
        svg_renderer: svg_renderer.clone(),
        font_family: theme.font_family.clone(),
        measurements: Mutex::new(Measurements {
            widths: HashMap::new(),
            remaining_budget: MEASUREMENT_BUDGET,
        }),
        error: OnceLock::new(),
        control: control.clone(),
    });
    let text_measurer = DeterministicTextMeasurer::default().with_width_callback({
        let label_measurer = label_measurer.clone();
        move |text, style| label_measurer.width(text, style)
    });
    let measurement_profile = TextMeasurementProfile::new(
        TextMeasurementProfileIdentity::new(MeasurementProfileId::new("zed.svg-renderer")?, "1")?,
        text_measurer,
    );
    let request = merman::SvgRequest {
        environment: merman::SvgEnvironment::deterministic()
            .with_text_measurement_policy(TextMeasurementPolicy::uniform(measurement_profile)),
        options: merman::svg::SvgRenderOptions {
            diagram_id: Some(diagram_id),
            ..merman::svg::SvgRenderOptions::default()
        },
        pipeline: Some(merman::svg::SvgPipeline::resvg_safe()),
        ..merman::SvgRequest::default()
    }
    .with_native_theme(theme.selection()?);

    let output = renderer.render_svg_data(merman::RenderRequest::svg(source, control, request));
    if let Some(error) = label_measurer.error.get() {
        return Err(anyhow!("failed to measure mermaid text: {error}"));
    }
    output
        .context("merman render failed")?
        .context("merman found no diagram")
}

const MEASUREMENT_BUDGET: usize = 2 << 20;

struct LabelMeasurer {
    svg_renderer: SvgRenderer,
    font_family: String,
    measurements: Mutex<Measurements>,
    error: OnceLock<String>,
    control: merman::OperationControl,
}

#[derive(PartialEq, Eq, Hash)]
struct FontKey {
    family: String,
    size_bits: u32,
    weight: String,
    style: String,
}

struct Measurements {
    widths: HashMap<FontKey, HashMap<String, f64>>,
    remaining_budget: usize,
}

impl LabelMeasurer {
    fn width(&self, text: &str, style: &TextStyle) -> f64 {
        if self.error.get().is_some() {
            return 0.0;
        }
        let font = SvgTextFont {
            family: style
                .font_family
                .as_deref()
                .filter(|family| !family.is_empty())
                .unwrap_or(&self.font_family),
            size: style.font_size as f32,
            weight: style.font_weight.as_deref().unwrap_or("normal"),
            style: style.font_style.as_deref().unwrap_or("normal"),
        };
        let mut measurements = self
            .measurements
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Measurements {
            widths,
            remaining_budget,
        } = &mut *measurements;
        let widths = widths
            .entry(FontKey {
                family: font.family.to_owned(),
                size_bits: font.size.to_bits(),
                weight: font.weight.to_owned(),
                style: font.style.to_owned(),
            })
            .or_default();
        if let Some(width) = widths.get(text) {
            return *width;
        }
        let Some(budget_after_measurement) = remaining_budget.checked_sub(measurement_cost(text))
        else {
            return self.fail("the diagram has too much text".to_string());
        };
        *remaining_budget = budget_after_measurement;
        let width = match self.svg_renderer.measure_text_width(text, &font) {
            Ok(width) => f64::from(width),
            Err(error) => return self.fail(error.to_string()),
        };
        widths.insert(text.to_owned(), width);
        width
    }

    fn fail(&self, error: String) -> f64 {
        self.error.get_or_init(|| error);
        self.control.cancel();
        0.0
    }
}

fn measurement_cost(text: &str) -> usize {
    let len = text.len();
    64 + len + len.saturating_mul(len) / 4096
}

fn to_merman_config(theme: &MermaidTheme) -> Result<merman::SourcePresentationConfig> {
    let mut secure_keys = merman::default_site_config()
        .as_value()
        .get("secure")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .context("merman has no default secure keys")?;
    secure_keys.extend(["themeVariables", "fontSize"].map(serde_json::Value::from));

    Ok(merman::SourcePresentationConfig::from_value(
        serde_json::json!({
            "look": "classic",
            "secure": secure_keys,
            "fontFamily": theme.font_family,
            // resvg can't rasterize HTML `<foreignObject>` labels, so merman's
            // raster-safe pipeline replaces them with wrapped native SVG text.
            "htmlLabels": true,
            "flowchart": {
                "htmlLabels": true,
                "padding": 16,
                "wrappingWidth": 200,
                "minNodeWidth": 0,
            },
            "state": {
                "wrappingWidth": 200,
                "minNodeWidth": 0,
            },
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svg_renderer;
    use crate::tests::parse_svg;
    use quick_xml::{Reader, events::Event};

    #[test]
    fn render_stage_applies_resvg_safe_pipeline() {
        let html_label_source =
            "classDiagram\n    class Shelter {\n        -List~Animal~ animals\n    }";
        let html_label_svg =
            render_mermaid(html_label_source, &MermaidTheme::default(), &svg_renderer())
                .expect("render failed");

        assert!(
            !html_label_svg.contains("<foreignObject"),
            "got: {html_label_svg}"
        );
        assert!(
            !html_label_svg.contains("&amp;lt;"),
            "got: {html_label_svg}"
        );

        let css_source = "sequenceDiagram\n    Alice->>Bob: Hello\n    Bob-->>Alice: Hi";
        let css_svg = render_mermaid(css_source, &MermaidTheme::default(), &svg_renderer())
            .expect("render failed");

        assert!(!css_svg.contains("@keyframes"), "got: {css_svg}");
        assert!(!css_svg.contains("@-webkit-keyframes"), "got: {css_svg}");
        assert!(!css_svg.contains(":root"), "got: {css_svg}");
        assert!(!css_svg.contains("animation:"), "got: {css_svg}");
        assert!(!css_svg.contains("animation-name:"), "got: {css_svg}");
    }

    #[test]
    fn long_flowchart_labels_render_as_wrapped_svg_text() {
        let source = "flowchart TD\n    \
            A[\"Pass 2: search transcript with annotation blocks excised, \
            map offsets back to buffer space\"] --> \
            |ambiguous or zero| B[\"Error describing where matches were found\"]";
        let svg = render_mermaid(source, &MermaidTheme::default(), &svg_renderer())
            .expect("render failed");

        assert!(!svg.contains("<foreignObject"), "got: {svg}");
        assert!(!svg.contains(
            "Pass 2: search transcript with annotation blocks excised, map offsets back to buffer space</text>"
        ));
        let wrapped_line_count = svg.matches("merman-foreignobject-fallback-text").count();
        assert!(
            wrapped_line_count > 3,
            "expected long labels to wrap onto multiple SVG text lines, got {wrapped_line_count}: {svg}"
        );
    }

    /// The wrapped lines survive the postprocessing: each keeps the theme's
    /// text size and the color that suits its node, and stays inside the node.
    #[test]
    fn wrapped_labels_keep_the_theme_after_postprocessing() {
        let source = "flowchart TD\n    \
            A[\"Pass 2: search transcript with annotation blocks excised, \
            map offsets back to buffer space\"]";
        let theme = MermaidTheme::default();
        let svg = crate::render_to_svg(source, &theme, crate::test_svg_renderer())
            .expect("render failed");
        let lines = svg
            .split("<text ")
            .skip(1)
            .filter(|tag| tag.contains("merman-foreignobject-fallback-text"))
            .collect::<Vec<_>>();
        assert!(lines.len() > 3, "expected the label to wrap: {svg}");
        for line in &lines {
            assert!(line.contains("font-size:16px"), "{line}");
        }
        let (_, geometry) =
            crate::render_to_svg_with_geometry(source, &theme, crate::test_svg_renderer())
                .expect("render failed");
        let node = geometry.nodes.first().expect("the node");
        let widest = lines
            .iter()
            .filter_map(|line| line.split('>').nth(1)?.split('<').next())
            .map(|content| content.chars().count())
            .max()
            .unwrap_or_default();
        // 16px text is well under 16px per character on average.
        assert!(
            (widest as f32) * 16.0 * 0.6 < node.rect[2],
            "{widest} {:?}",
            node.rect
        );

        for (accent, light_ink) in [(0x000000, true), (0xffffff, false)] {
            let theme = MermaidTheme {
                accents: [gpui::rgb(accent).into(); 8],
                ..MermaidTheme::default()
            };
            let svg = crate::render_to_svg(source, &theme, crate::test_svg_renderer())
                .expect("render failed");
            let tree = parse_svg(&svg);
            let texts = text_nodes(tree.root());
            assert_eq!(texts.len(), lines.len());
            for span in texts
                .iter()
                .flat_map(|text| text.chunks())
                .flat_map(|chunk| chunk.spans())
            {
                let Some(usvg::Paint::Color(ink)) = span.fill().map(|fill| fill.paint()) else {
                    panic!("a line has no solid text fill: {svg}");
                };
                for channel in [ink.red, ink.green, ink.blue] {
                    assert!(
                        if light_ink {
                            channel > 192
                        } else {
                            channel < 64
                        },
                        "{ink:?} on a node in {accent:06x}"
                    );
                }
            }
        }
    }

    /// The drawn lines of every foreignObject fallback label: where each is
    /// anchored (its center), in `viewBox` coordinates, and how wide the
    /// renderer draws it in the font the `<text>` itself asks for. The width
    /// has to come from the font: the kana of a UI font such as Yu Gothic UI
    /// are narrower than an em, those of Meiryo are not.
    fn fallback_lines(svg: &str) -> Vec<(String, f32, f32, f32)> {
        let svg = crate::inline_label_uses(svg);
        let mut reader = Reader::from_str(&svg);
        let mut offsets = vec![(0.0_f32, 0.0_f32)];
        let mut open_line: Option<(f32, f32, String, String)> = None;
        let mut lines = Vec::new();
        loop {
            match reader
                .read_event()
                .expect("a rendered diagram is well-formed")
            {
                Event::Eof => break,
                Event::Start(element) => {
                    let (parent_x, parent_y) = offsets.last().copied().unwrap_or_default();
                    let (dx, dy) = translate_of(&attribute(&element, "transform"));
                    offsets.push((parent_x + dx, parent_y + dy));
                    if element.name().as_ref() == b"text"
                        && attribute(&element, "class")
                            .contains("merman-foreignobject-fallback-text")
                    {
                        let number = |name: &str| attribute(&element, name).parse::<f32>().ok();
                        if let (Some(x), Some(y)) = (number("x"), number("y")) {
                            let style = attribute(&element, "style");
                            let style = quick_xml::escape::unescape(&style)
                                .expect("style is not well-formed")
                                .into_owned();
                            open_line = Some((parent_x + x, parent_y + y, style, String::new()));
                        }
                    }
                }
                Event::Text(text) => {
                    if let Some((.., content)) = open_line.as_mut() {
                        content.push_str(&String::from_utf8_lossy(&text));
                    }
                }
                Event::End(_) => {
                    offsets.pop();
                    if let Some((x, y, style, content)) = open_line.take() {
                        let declared = |name: &str| {
                            style
                                .split(';')
                                .filter_map(|declaration| declaration.split_once(':'))
                                .find_map(|(key, value)| (key.trim() == name).then(|| value.trim()))
                                .unwrap_or_else(|| panic!("the line sets no {name}: {style}"))
                        };
                        let font = SvgTextFont {
                            family: declared("font-family"),
                            size: declared("font-size")
                                .trim_end_matches("px")
                                .parse()
                                .expect("font-size is not in pixels"),
                            weight: declared("font-weight"),
                            style: declared("font-style"),
                        };
                        let width = crate::test_svg_renderer()
                            .measure_text_width(&content, &font)
                            .expect("the line should be measurable");
                        lines.push((content, x, y, width));
                    }
                }
                _ => {}
            }
        }
        lines
    }

    fn attribute(element: &quick_xml::events::BytesStart<'_>, name: &str) -> String {
        element
            .try_get_attribute(name)
            .expect("attribute is not well-formed")
            .map(|attribute| String::from_utf8_lossy(&attribute.value).into_owned())
            .unwrap_or_default()
    }

    fn translate_of(transform: &str) -> (f32, f32) {
        let Some(arguments) = transform
            .split_once("translate(")
            .and_then(|(_, rest)| rest.split_once(')'))
            .map(|(arguments, _)| arguments)
        else {
            return (0.0, 0.0);
        };
        let mut numbers = arguments
            .split([',', ' '])
            .filter(|part| !part.is_empty())
            .map(|part| part.parse::<f32>().unwrap_or(0.0));
        (numbers.next().unwrap_or(0.0), numbers.next().unwrap_or(0.0))
    }

    const LONG_JAPANESE: &str = "長い日本語のラベルがノードの箱からはみ出さないかを確かめる";

    /// Mermaid wraps a long Japanese label inside its node: the browser breaks
    /// between CJK characters, and merman sizes the node the same way. Its
    /// foreignObject fallback text used to break only at spaces, so the label
    /// ran out of the node on one line; since `merman` 0.9 it breaks where the
    /// layout did.
    #[test]
    fn long_japanese_labels_wrap_inside_their_node() {
        // Proportional and full-width kana wrap at different characters. Where
        // Meiryo is not installed, its label is drawn in the platform's
        // sans-serif font.
        for family in ["IBM Plex Sans", "Meiryo"] {
            let theme = MermaidTheme {
                font_family: family.to_string(),
                ..MermaidTheme::default()
            };
            for source in [
                format!("flowchart TD\n    B{{{LONG_JAPANESE}}}"),
                format!("flowchart TD\n    B[{LONG_JAPANESE}]"),
                format!("flowchart TD\n    B({LONG_JAPANESE})"),
                format!("flowchart TD\n    B(({LONG_JAPANESE}))"),
                format!("flowchart TD\n    B[\"日本語と English が混在した{LONG_JAPANESE}\"]"),
                format!("flowchart TD\n    B[\"一行目<br>{LONG_JAPANESE}\"]"),
                format!("flowchart TD\n    B[\"`**太字**の{LONG_JAPANESE}`\"]"),
                format!("flowchart LR\n    A -->|{LONG_JAPANESE}| B"),
                format!(
                    "stateDiagram-v2\n    state \"{LONG_JAPANESE}\" as s1\n    s1 --> s2 : {LONG_JAPANESE}"
                ),
                format!("classDiagram\n    class A[\"{LONG_JAPANESE}\"]"),
                format!("erDiagram\n    顧客 ||--o{{ 注文 : \"{LONG_JAPANESE}\""),
            ] {
                let (svg, geometry) =
                    crate::render_to_svg_with_geometry(&source, &theme, crate::test_svg_renderer())
                        .expect("render failed");
                let lines = fallback_lines(&svg);
                let drawn = lines
                    .iter()
                    .map(|(content, ..)| content.as_str())
                    .collect::<String>();
                assert!(
                    drawn.contains("はみ出さないかを確かめる"),
                    "the label should be drawn as fallback text: {source}
{lines:?}"
                );
                let boxes = geometry
                    .nodes
                    .iter()
                    .map(|node| node.rect)
                    .chain(geometry.edges.iter().filter_map(|edge| edge.label_rect))
                    .collect::<Vec<_>>();
                for (content, x, y, width) in &lines {
                    let Some(rect) = boxes
                        .iter()
                        .filter(|rect| {
                            rect[0] <= *x
                                && *x <= rect[0] + rect[2]
                                && rect[1] <= *y
                                && *y <= rect[1] + rect[3]
                        })
                        .min_by(|a, b| (a[2] * a[3]).total_cmp(&(b[2] * b[3])))
                    else {
                        continue;
                    };
                    assert!(
                        *width <= rect[2],
                        "{family}: {source}\nthe line {content:?} ({width}px) is wider than its box {rect:?}"
                    );
                }
                // Mermaid wraps neither a class name nor an ER relationship's
                // label; their box grows to the whole line instead.
                if !source.starts_with("classDiagram") && !source.starts_with("erDiagram") {
                    let long_lines = lines
                        .iter()
                        .filter(|(content, ..)| content.chars().count() > 20)
                        .count();
                    assert_eq!(long_lines, 0, "{source}: {lines:?}");
                }
            }

            // A mind map is not mapped for clicking, so its lines are held to the
            // 200px Mermaid wraps its labels at.
            let source = format!("mindmap\n  root(({LONG_JAPANESE}))\n    {LONG_JAPANESE}");
            let svg = crate::render_to_svg(&source, &theme, crate::test_svg_renderer())
                .expect("render failed");
            let lines = fallback_lines(&svg);
            assert!(lines.len() > 2, "{lines:?}");
            for (content, _, _, width) in &lines {
                assert!(*width <= 200.0, "{content:?} is {width}px wide");
            }
        }
    }

    #[test]
    fn class_diagram_labels_keep_sixteen_pixel_font_size() {
        let source = r#"classDiagram
            class User {
                +String id
                +String name
                +signIn()
            }
        "#;
        let theme = MermaidTheme::default();
        let svg = render_mermaid(source, &theme, &svg_renderer()).expect("render failed");
        let tree = parse_svg(&svg);

        assert_eq!(text_font_size(tree.root(), "User"), Some(16.0));
        assert_eq!(text_font_size(tree.root(), "+String name"), Some(16.0));
    }

    #[test]
    fn mindmap_renders_drawable_svg() {
        let source = r#"mindmap
            root((Application))
                Frontend
                    Components
                    State
                    Routing
                Backend
                    API
                    Authentication
                    Jobs
                Data
                    Database
                    Cache
                    Backups
                Operations
                    Monitoring
                    Deployment
        "#;
        let theme = MermaidTheme::default();
        let svg = render_mermaid(source, &theme, &svg_renderer()).expect("render failed");
        let tree = parse_svg(&svg);

        assert!(tree.root().has_children(), "got: {svg}");
        assert!(
            text_font_size(tree.root(), "Application").is_some(),
            "got: {svg}"
        );
    }

    #[test]
    fn html_labels_fit_their_viewports() {
        let wide_members = "class User {\n    +String WWWWWWWWWWWWWWWWWWWW\n}";
        let diagrams = [
            (
                "IBM Plex Sans",
                "classDiagram\nclass A {\n    +MMMMMMMMMMMMMMMM()\n}".to_string(),
            ),
            (
                "Lilex",
                "classDiagram\nclass iiiiiiiiii {\n    +WWWWWWWW()\n}".to_string(),
            ),
            (
                "IBM Plex Sans",
                format!(
                    "classDiagram\n%%{{init: {{\"themeVariables\": {{\"fontSize\": \"1.5em\"}}}}}}%%\n{wide_members}"
                ),
            ),
            (
                "IBM Plex Sans",
                format!(
                    "classDiagram\n%%{{init: {{\"themeVariables\": {{\"fontSize\": \"64px\"}}}}}}%%\n{wide_members}"
                ),
            ),
            (
                "IBM Plex Sans",
                "stateDiagram-v2\n    [*] --> Teardown\n    Teardown : members kicked\n    Teardown : group deleted"
                    .to_string(),
            ),
            (
                "IBM Plex Sans",
                "erDiagram\n    ORDER {\n        string shipping_address_line_one\n    }".to_string(),
            ),
            (
                "IBM Plex Sans",
                "mindmap\n    root((Root))\n        First\n        second[A<br/>B]".to_string(),
            ),
            (
                "IBM Plex Sans",
                "classDiagram\nclass 顧客 {\n    +文字列 名前😀\n}".to_string(),
            ),
        ];
        let svg_renderer = svg_renderer();

        for (font_family, source) in diagrams {
            let theme = MermaidTheme {
                font_family: font_family.to_string(),
                ..MermaidTheme::default()
            };
            let svg = render_mermaid(&source, &theme, &svg_renderer).expect("render failed");
            let labels = viewport_labels(&svg);
            assert!(!labels.is_empty(), "no label viewports in: {svg}");

            for label in labels {
                let text_width = label.measured_width(&svg_renderer);
                assert!(
                    text_width <= label.viewport_width + 0.01,
                    "{:?} is {text_width}px wide in a {}px viewport of: {source}",
                    label.text,
                    label.viewport_width,
                );
            }
        }
    }

    #[test]
    fn identical_labels_with_different_fonts_get_their_own_widths() {
        let renderer = svg_renderer();
        let theme = MermaidTheme {
            font_family: "IBM Plex Sans".into(),
            ..MermaidTheme::default()
        };
        let svg = render_mermaid(
            "flowchart LR\nA[iiiiiiiiiiiiii] --> B[iiiiiiiiiiiiii]\nstyle B font-family:Lilex",
            &theme,
            &renderer,
        )
        .expect("render failed");
        let labels = viewport_labels(&svg);
        assert_eq!(labels.len(), 2);
        assert!(
            labels
                .iter()
                .any(|label| label.font_family.contains("IBM Plex Sans"))
        );
        assert!(
            labels
                .iter()
                .any(|label| label.font_family.contains("Lilex"))
        );
        for label in labels {
            let width = label.measured_width(&renderer);
            assert!(
                (label.viewport_width - width).abs() <= 1.0,
                "{}: viewport {}px, rendered text {width}px",
                label.font_family,
                label.viewport_width
            );
        }
    }

    #[test]
    fn state_descriptions_do_not_overlap() {
        let source = "stateDiagram-v2\n    [*] --> Teardown\n    Teardown : members kicked\n    Teardown : group deleted";
        let theme = MermaidTheme::default();
        let svg = render_mermaid(source, &theme, &svg_renderer()).expect("render failed");
        let tree = parse_svg(&svg);
        let bounds = |expected_text| text_node(tree.root(), expected_text).abs_bounding_box();

        let first = bounds("members kicked");
        let second = bounds("group deleted");
        assert!(
            first.bottom() <= second.top(),
            "descriptions overlap: {first:?} and {second:?}"
        );
    }

    #[test]
    fn mindmap_labels_pick_ink_for_the_node_fill() {
        let source = "mindmap\n    root((Root))\n        First\n        second[A<br/>B]";
        let theme = MermaidTheme {
            accents: std::array::from_fn(|i| {
                gpui::rgb(if i % 2 == 0 { 0 } else { 0xffffff }).into()
            }),
            ..MermaidTheme::default()
        };
        let svg = render_mermaid(source, &theme, &svg_renderer()).expect("render failed");
        let tree = parse_svg(&svg);

        for (label, light_ink) in [("First", true), ("A", false), ("B", false)] {
            let span = &text_node(tree.root(), label).chunks()[0].spans()[0];
            let Some(usvg::Paint::Color(ink)) = span.fill().map(|fill| fill.paint()) else {
                panic!("{label} has no solid text fill");
            };
            for channel in [ink.red, ink.green, ink.blue] {
                assert!(
                    if light_ink {
                        channel > 192
                    } else {
                        channel < 64
                    },
                    "{label}: {ink:?}"
                );
            }
        }
    }

    #[test]
    fn native_titles_are_bold_and_authored_label_spacing_is_preserved() {
        let theme = MermaidTheme::default();
        let render = |source| {
            let svg = render_mermaid(source, &theme, &svg_renderer()).expect("render failed");
            parse_svg(&svg)
        };

        let class_diagram = render("classDiagram\n    class User");
        let title = text_node(class_diagram.root(), "User");
        assert_eq!(title.chunks()[0].spans()[0].font().weight(), 700);

        let flowchart =
            render("flowchart LR\n    A[Label]\n    style A letter-spacing:3px,word-spacing:6px");
        let label = &text_node(flowchart.root(), "Label").chunks()[0].spans()[0];
        assert_eq!((label.letter_spacing(), label.word_spacing()), (3.0, 6.0));
    }

    #[test]
    fn diagram_directives_cannot_restyle_diagrams() {
        let sources = [
            "%%{init: {\"themeCSS\": \".node rect { fill: #abcdef; }\"}}%%\nflowchart LR\n    A --> B",
            "flowchart LR\n%%{init: {\"themeVariables\": {\"primaryColor\": \"#abcdef\", \"lineColor\": \"#abcdef\"}}}%%\n    A --> B",
        ];

        for source in sources {
            let svg = render_mermaid(source, &MermaidTheme::default(), &svg_renderer())
                .expect("render failed");
            assert_eq!(svg.matches("#abcdef").count(), 0, "{source}");
        }
    }

    #[test]
    fn edge_label_backgrounds_use_theme_color() {
        let source = "classDiagram\n    Animal <|-- Dog : inherits";
        let theme = MermaidTheme {
            background: gpui::Hsla::from(gpui::rgb(0x123456)),
            ..MermaidTheme::default()
        };
        let svg = render_mermaid(source, &theme, &svg_renderer()).expect("render failed");

        let document = usvg::roxmltree::Document::parse(&svg).expect("invalid SVG");
        let label = document
            .descendants()
            .find(|node| node.has_tag_name("text") && node.text() == Some("inherits"))
            .expect("missing edge label");
        assert!(label.prev_siblings().any(|node| {
            node.has_tag_name("rect") && node.attribute("fill") == Some("#123456")
        }));
    }

    #[test]
    fn label_viewports_do_not_clip_text() {
        let source = "classDiagram\n    class A {\n        +e\u{301}\u{302}\u{303}\u{304}\u{306}\u{307}\u{308}\u{30a}\n    }";
        let theme = MermaidTheme::default();
        let svg = render_mermaid(source, &theme, &svg_renderer()).expect("render failed");
        let tree = parse_svg(&svg);

        assert_eq!(text_nodes(tree.root()).len(), 2);
        assert_eq!(clipped_group_count(tree.root()), 0);
    }

    #[test]
    fn diagrams_with_too_much_text_to_measure_fail_to_render() {
        let source = format!(
            "flowchart TD\nA[\"{}{}\"]",
            "\u{200b}\u{200c}".repeat(20_000),
            "M ".repeat(100)
        );
        let error = render_mermaid(&source, &MermaidTheme::default(), &svg_renderer())
            .expect_err("render succeeded");

        assert_eq!(
            error.to_string(),
            "failed to measure mermaid text: the diagram has too much text"
        );
    }

    #[test]
    fn measuring_past_the_budget_cancels_the_render() {
        let control = merman::OperationControl::new();
        let label_measurer = LabelMeasurer {
            svg_renderer: svg_renderer(),
            font_family: "IBM Plex Sans".to_string(),
            measurements: Mutex::new(Measurements {
                widths: HashMap::new(),
                remaining_budget: 0,
            }),
            error: OnceLock::new(),
            control: control.clone(),
        };

        assert_eq!(label_measurer.width("label", &TextStyle::default()), 0.0);
        assert!(control.is_cancelled());
    }

    struct ViewportLabel {
        viewport_width: f32,
        text: String,
        font_family: String,
        font_size: f32,
        font_weight: String,
        font_style: String,
    }

    impl ViewportLabel {
        fn measured_width(&self, renderer: &SvgRenderer) -> f32 {
            let font = SvgTextFont {
                family: &self.font_family,
                size: self.font_size,
                weight: &self.font_weight,
                style: &self.font_style,
            };
            renderer
                .measure_text_width(&self.text, &font)
                .expect("measuring failed")
        }
    }

    fn viewport_labels(svg: &str) -> Vec<ViewportLabel> {
        let document = usvg::roxmltree::Document::parse(svg).expect("invalid SVG");
        document
            .descendants()
            .filter(|node| node.has_tag_name("text"))
            .filter_map(|label| {
                let viewport = label.ancestors().find(|node| node.has_tag_name("svg"))?;
                if viewport == document.root_element() {
                    return None;
                }
                let declaration = |name| {
                    label
                        .attribute("style")
                        .expect("missing label style")
                        .split(';')
                        .filter_map(|entry| entry.split_once(':'))
                        .find(|(property, _)| property.trim() == name)
                        .expect("missing label style declaration")
                        .1
                        .trim()
                };
                Some(ViewportLabel {
                    viewport_width: viewport
                        .attribute("width")
                        .expect("missing viewport width")
                        .parse()
                        .expect("invalid viewport width"),
                    text: label
                        .descendants()
                        .filter(|node| node.is_text())
                        .filter_map(|node| node.text())
                        .collect(),
                    font_family: declaration("font-family").to_string(),
                    font_size: declaration("font-size")
                        .trim_end_matches("px")
                        .parse()
                        .expect("invalid font size"),
                    font_weight: declaration("font-weight").to_string(),
                    font_style: declaration("font-style").to_string(),
                })
            })
            .collect()
    }

    fn clipped_group_count(group: &usvg::Group) -> usize {
        group
            .children()
            .iter()
            .map(|node| match node {
                usvg::Node::Group(group) => {
                    usize::from(group.clip_path().is_some()) + clipped_group_count(group)
                }
                usvg::Node::Text(_) | usvg::Node::Path(_) | usvg::Node::Image(_) => 0,
            })
            .sum()
    }

    fn text_node<'a>(group: &'a usvg::Group, expected_text: &str) -> &'a usvg::Text {
        text_nodes(group)
            .into_iter()
            .find(|text| {
                text.chunks()
                    .iter()
                    .any(|chunk| chunk.text() == expected_text)
            })
            .expect("text is missing")
    }

    fn text_nodes(group: &usvg::Group) -> Vec<&usvg::Text> {
        group
            .children()
            .iter()
            .flat_map(|node| match node {
                usvg::Node::Group(group) => text_nodes(group),
                usvg::Node::Text(text) => vec![&**text],
                usvg::Node::Path(_) | usvg::Node::Image(_) => Vec::new(),
            })
            .collect()
    }

    fn text_font_size(group: &usvg::Group, expected_text: &str) -> Option<f32> {
        for node in group.children() {
            match node {
                usvg::Node::Group(group) => {
                    if let Some(font_size) = text_font_size(group, expected_text) {
                        return Some(font_size);
                    }
                }
                usvg::Node::Text(text) => {
                    for chunk in text.chunks() {
                        if chunk.text() == expected_text {
                            return chunk.spans().first().map(|span| span.font_size().get());
                        }
                    }
                }
                usvg::Node::Path(_) | usvg::Node::Image(_) => {}
            }
        }

        None
    }
}
