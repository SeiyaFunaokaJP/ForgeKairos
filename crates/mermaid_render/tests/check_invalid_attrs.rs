use anyhow::{Context as _, Result, ensure};
use gpui::{Hsla, SvgRenderer, rgb};
use mermaid_render::{MermaidTheme, render_to_svg, test_svg_renderer};

const GALLERY: &str = include_str!("gallery.md");

/// The kinds the preview used to refuse for want of readable colors. Most are
/// the insert menu's templates (`MermaidDiagramKind::template` in the editor
/// crate), since those are what a user sees first.
const NEWER_DIAGRAMS: &[(&str, &str)] = &[
    (
        "radar",
        r#"radar-beta
    %% axis で軸、curve で系列。値は軸の順に並べる
    title スキルの比較
    axis design["設計"], build["実装"], test["テスト"], ops["運用"]
    curve a["Aさん"]{4, 3, 5, 2}
    curve b["Bさん"]{2, 5, 3, 4}
    max 5"#,
    ),
    (
        "requirement",
        r#"requirementDiagram
    %% requirement は要求、element は満たす側。- satisfies -> で結ぶ
    requirement login {
        id: 1
        text: "ログインできること"
        risk: high
        verifymethod: test
    }
    element login_page {
        type: "画面"
    }
    login_page - satisfies -> login"#,
    ),
    (
        "c4-context",
        r#"C4Context
    %% Person は利用者、System は自システム、System_Ext は外部、Rel は関係
    title 受注システムの全体像
    Person(customer, "顧客", "商品を注文する")
    System(shop, "受注システム", "注文を受け付ける")
    System_Ext(mail, "メール配信", "通知を送る")
    Rel(customer, shop, "注文する")
    Rel(shop, mail, "通知を依頼する")"#,
    ),
    (
        "c4-container",
        r#"C4Container
    title 受注システムのコンテナ
    Person(customer, "顧客")
    Container_Boundary(shop, "受注システム") {
        Container(web, "Web", "Rust", "画面を出す")
        ContainerDb(db, "DB", "SQLite", "注文を保存する")
    }
    Rel(customer, web, "注文する")
    Rel(web, db, "読み書きする")"#,
    ),
    (
        "c4-component",
        r#"C4Component
    title Web のコンポーネント
    Container_Boundary(web, "Web") {
        Component(form, "注文フォーム", "HTML")
        Component(api, "注文 API", "Rust")
    }
    Rel(form, api, "送信する")"#,
    ),
    (
        "c4-dynamic",
        r#"C4Dynamic
    title 注文の流れ
    Person(customer, "顧客")
    Container(web, "Web", "Rust")
    ContainerDb(db, "DB", "SQLite")
    Rel(customer, web, "注文する")
    Rel(web, db, "保存する")"#,
    ),
    (
        "c4-deployment",
        r#"C4Deployment
    title 配置
    Deployment_Node(server, "サーバー", "Linux") {
        Container(web, "Web", "Rust")
    }
    Deployment_Node(storage, "ストレージ", "SSD") {
        ContainerDb(db, "DB", "SQLite")
    }
    Rel(web, db, "読み書きする")"#,
    ),
    (
        "block",
        r#"block-beta
    %% columns で列の数を決め、space は空きマス、--> で矢印
    columns 3
    input["入力"] process["処理"] output["出力"]
    space log["記録"] space
    input --> process
    process --> output
    process --> log"#,
    ),
    (
        "sankey",
        r#"sankey-beta
    %% 1 行が 流れ元,流れ先,量。名前は半角英数字で書く (Mermaid は日本語の名前を読めない)
    Power,Home,30
    Power,Factory,50
    Gas,Home,20
    Gas,Factory,10"#,
    ),
    (
        "packet",
        r#"packet-beta
    %% 開始ビット-終了ビット: "項目名"
    title UDP ヘッダー
    0-15: "送信元ポート"
    16-31: "宛先ポート"
    32-47: "長さ"
    48-63: "チェックサム"
    64-95: "データ (可変長)""#,
    ),
    (
        "venn",
        r#"venn-beta
    %% set で集合、union で重なりに名前を付ける
    title 担当の重なり
    set Front["フロントエンド"]
    set Back["バックエンド"]
    union Front,Back["API"]"#,
    ),
    (
        "kanban",
        r#"kanban
    %% 字下げの浅い行が列、深い行がカード
    todo[未着手]
        spec[仕様を書く]
        screen[画面を作る]
    doing[作業中]
        api[API を作る]
    done[完了]
        setup[環境を整える]"#,
    ),
    (
        "treemap",
        r#"treemap-beta
    %% 字下げで入れ子。末端の項目に : で値を付ける
    "開発費"
        "設計": 30
        "実装": 50
    "運用費"
        "保守": 15
        "監視": 5"#,
    ),
    (
        "architecture",
        r#"architecture-beta
    %% group はまとまり、service は部品。:L :R :T :B で線をつなぐ辺を決める
    group app(cloud)["アプリ"]
    service web(server)["Web サーバー"] in app
    service db(database)["データベース"] in app
    service disk(disk)["ストレージ"] in app
    web:R -- L:db
    web:B -- T:disk"#,
    ),
    (
        "treeView",
        r#"treeView-beta
    %% 字下げで階層を表す
    "プロジェクト"
        "src"
            "main.rs"
            "lib.rs"
        "docs"
            "README.md""#,
    ),
    (
        "ishikawa",
        r#"ishikawa-beta
    %% 最初の行が結果、字下げした行が要因
    不良品が多い
        人
            経験が浅い
        方法
            手順書が古い
        材料
            仕入れ先のばらつき"#,
    ),
    (
        "eventmodeling",
        r#"eventmodeling
    %% tf 番号 種類 名前。ui は画面、cmd は操作、evt は出来事、rmo は読み取りモデル。名前は半角英数字で書く (Mermaid は日本語の名前を読めない)
    tf 01 ui CartScreen
    tf 02 cmd AddItem
    tf 03 evt ItemAdded
    tf 04 rmo CartItems ->> 03"#,
    ),
];

/// The gallery's diagrams of families whose merman feature this crate does not
/// turn on, by the word each opens with.
const FAMILIES_NOT_COMPILED: &[&str] = &[
    "agentflow-beta",
    "cynefin-beta",
    "info",
    "railroad-beta",
    "swimlane-beta",
    "usecase-beta",
    "wardley-beta",
    "zenuml",
];

fn dark_theme() -> MermaidTheme {
    MermaidTheme {
        dark_mode: true,
        font_family: "system-ui".into(),
        background: rgb(0x282c33).into(),
        surface: rgb(0x2f343e).into(),
        container: rgb(0x363c46).into(),
        border: rgb(0x464b57).into(),
        text: rgb(0xdce0e5).into(),
        warning: rgb(0xe5c07b).into(),
        error: rgb(0xe06c75).into(),
        accents: [
            0x74ade8, 0xbe5046, 0xbf956a, 0xb477cf, 0x6eb4bf, 0xd07277, 0xdec184, 0xa1c181,
        ]
        .map(|color| rgb(color).into()),
    }
}

fn check_svg_attributes(svg: &str) -> Result<()> {
    for invalid in ["NaN", "fill: ;", "fill:;", "stroke: ;", "stroke:;"] {
        ensure!(!svg.contains(invalid), "invalid SVG value: {invalid}");
    }
    let document = usvg::roxmltree::Document::parse(svg)?;
    for attribute in document.descendants().flat_map(|node| node.attributes()) {
        let name = attribute.name();
        if matches!(
            name,
            "fill"
                | "stroke"
                | "width"
                | "height"
                | "x"
                | "y"
                | "cx"
                | "cy"
                | "r"
                | "rx"
                | "ry"
                | "stroke-width"
        ) {
            ensure!(
                !attribute.value().trim().is_empty(),
                "empty SVG attribute: {name}"
            );
        }
        if matches!(name, "width" | "height") {
            ensure!(
                !attribute.value().ends_with("px"),
                "unexpected unit on {name}"
            );
        }
    }
    Ok(())
}

fn gallery_diagrams(markdown: &str) -> Vec<String> {
    markdown
        .replace("\r\n", "\n")
        .split("```mermaid\n")
        .skip(1)
        .map(|block| {
            block
                .split_once("\n```")
                .expect("unclosed diagram in gallery.md")
                .0
                .to_owned()
        })
        .collect()
}

#[test]
fn gallery_accepts_windows_line_endings() {
    let lf = GALLERY.replace("\r\n", "\n");
    let crlf = lf.replace('\n', "\r\n");
    assert_eq!(gallery_diagrams(&crlf), gallery_diagrams(&lf));
}

#[test]
fn all_diagram_families_rasterize_in_light_and_dark_themes() -> Result<()> {
    let renderer = svg_renderer();
    let diagrams = gallery_diagrams(GALLERY);
    assert_eq!(
        diagrams.len(),
        38,
        "34 families, including five C4 variants"
    );
    let diagrams = diagrams
        .into_iter()
        .filter(|source| {
            !source
                .split_whitespace()
                .next()
                .is_some_and(|keyword| FAMILIES_NOT_COMPILED.contains(&keyword))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        diagrams.len(),
        38 - FAMILIES_NOT_COMPILED.len(),
        "the 26 families this crate draws, including five C4 variants"
    );
    for theme in [MermaidTheme::default(), dark_theme()] {
        for source in &diagrams {
            let svg = render_to_svg(source, &theme, &renderer).with_context(|| source.clone())?;
            check_svg_attributes(&svg).with_context(|| source.clone())?;
            let frame = renderer.render_single_frame(svg.as_bytes(), 1.0)?;
            let mut pixels = frame.as_bytes(0).context("missing frame")?.chunks_exact(4);
            let first = pixels.next().context("empty raster")?;
            ensure!(
                pixels.any(|pixel| pixel != first),
                "blank diagram: {source}"
            );
        }
    }
    assert!(render_to_svg("not-a-diagram", &dark_theme(), &renderer).is_err());
    Ok(())
}

fn bgra(color: Hsla) -> [u8; 4] {
    let gpui::Rgba { r, g, b, a } = color.into();
    [b, g, r, a].map(|channel| (channel * 255.0).round() as u8)
}

#[test]
fn editor_palette_is_painted_across_families() -> Result<()> {
    let renderer = svg_renderer();
    for theme in [MermaidTheme::default(), dark_theme()] {
        for (source, fills) in [
            ("flowchart LR\nA --> B", &theme.accents[..2]),
            ("stateDiagram-v2\nIdle --> Processing", &theme.accents[..2]),
            (
                "C4Context\nPerson(u, \"Reader\")\nSystem(s, \"Catalog\")\nRel(u, s, \"Reads\")",
                &theme.accents[..2],
            ),
            (
                "C4Component\nComponent_Ext(api, \"Catalog\", \"HTTP\")",
                std::slice::from_ref(&theme.surface),
            ),
        ] {
            let svg = render_to_svg(source, &theme, &renderer)?;
            let frame = renderer.render_single_frame(svg.as_bytes(), 1.0)?;
            let bytes = frame.as_bytes(0).context("missing frame")?;
            for &fill in fills {
                let expected = bgra(fill);
                ensure!(
                    bytes.chunks_exact(4).any(|pixel| pixel == expected),
                    "{source}: missing {expected:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn generics_not_double_escaped() -> Result<()> {
    let svg = render_to_svg(
        "classDiagram\n    class Shelter {\n        -List~Animal~ animals\n        +adopt(Animal a) bool\n    }",
        &dark_theme(),
        &svg_renderer(),
    )?;
    assert!(!svg.contains("&amp;lt;") && !svg.contains("&amp;gt;"));
    Ok(())
}

fn both_themes() -> [(&'static str, MermaidTheme); 2] {
    // A family the test font database can resolve, so usvg keeps the text.
    let dark = MermaidTheme {
        font_family: "IBM Plex Sans, sans-serif".to_string(),
        ..dark_theme()
    };
    [("light", MermaidTheme::default()), ("dark", dark)]
}

fn render_newer(name: &str, theme_name: &str, theme: &MermaidTheme) -> String {
    let source = NEWER_DIAGRAMS
        .iter()
        .find(|(sample_name, _)| *sample_name == name)
        .map(|(_, source)| *source)
        .unwrap_or_else(|| panic!("no sample named {name}"));
    mermaid_render::render_to_svg(source, theme, &svg_renderer()).unwrap_or_else(|error| {
        panic!("{name} should render with the {theme_name} theme: {error:#}")
    })
}

#[test]
fn newer_diagrams_render_without_invalid_attributes() {
    let mut all_issues = Vec::new();
    for (theme_name, theme) in both_themes() {
        for (name, _) in NEWER_DIAGRAMS {
            let svg = render_newer(name, theme_name, &theme);
            if let Err(error) = check_svg_attributes(&svg) {
                all_issues.push(format!("{name} ({theme_name}): {error:#}"));
            }
        }
    }
    assert!(
        all_issues.is_empty(),
        "Found {} issues:\n\n{}",
        all_issues.len(),
        all_issues.join("\n")
    );
}

fn parse_with_fonts(svg: &str) -> usvg::Tree {
    const IBM_PLEX_REGULAR: &[u8] =
        include_bytes!("../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf");
    const IBM_PLEX_SEMIBOLD: &[u8] =
        include_bytes!("../../../assets/fonts/ibm-plex-sans/IBMPlexSans-SemiBold.ttf");
    let mut database = usvg::fontdb::Database::new();
    database.load_font_data(IBM_PLEX_REGULAR.to_vec());
    database.load_font_data(IBM_PLEX_SEMIBOLD.to_vec());
    database.set_sans_serif_family("IBM Plex Sans");
    let font_resolver = usvg::FontdbResolver::new(move || database);
    let resolvers = usvg::Resolvers {
        font: &font_resolver,
        ..usvg::Resolvers::default()
    };
    usvg::Tree::from_data(svg.as_bytes(), &usvg::Options::default(), &resolvers)
        .expect("the SVG should parse")
}

struct PaintedText {
    content: String,
    /// As resolved after the stylesheet.
    fill: [u8; 3],
    /// What the shapes painted earlier leave under the middle of the text,
    /// taking each shape as its bounding box.
    behind: [u8; 3],
}

struct PaintedColors {
    background: [u8; 3],
    texts: Vec<PaintedText>,
    strokes: Vec<[u8; 3]>,
    shapes: Vec<(usvg::Rect, [u8; 3], f32)>,
}

impl PaintedColors {
    fn new(background: [u8; 3]) -> Self {
        Self {
            background,
            texts: Vec::new(),
            strokes: Vec::new(),
            shapes: Vec::new(),
        }
    }

    fn behind(&self, bounds: usvg::Rect) -> [u8; 3] {
        let x = (bounds.left() + bounds.right()) / 2.0;
        let y = (bounds.top() + bounds.bottom()) / 2.0;
        let mut color = self.background.map(f32::from);
        for (shape, fill, opacity) in &self.shapes {
            if shape.left() <= x && x <= shape.right() && shape.top() <= y && y <= shape.bottom() {
                for (channel, fill) in color.iter_mut().zip(fill) {
                    *channel += (f32::from(*fill) - *channel) * opacity;
                }
            }
        }
        color.map(|channel| channel.round() as u8)
    }
}

fn solid(paint: &usvg::Paint) -> Option<[u8; 3]> {
    match paint {
        usvg::Paint::Color(color) => Some([color.red, color.green, color.blue]),
        _ => None,
    }
}

fn collect_colors(group: &usvg::Group, opacity: f32, colors: &mut PaintedColors) {
    let opacity = opacity * group.opacity().get();
    for node in group.children() {
        match node {
            usvg::Node::Group(group) => collect_colors(group, opacity, colors),
            usvg::Node::Path(path) => {
                if let Some(fill) = path.fill()
                    && let Some(color) = solid(fill.paint())
                {
                    colors.shapes.push((
                        path.abs_bounding_box()
                            .expect("a filled path has a bounding box"),
                        color,
                        opacity * fill.opacity().get(),
                    ));
                }
                if let Some(stroke) = path.stroke()
                    && stroke.opacity().get() > 0.0
                    && let Some(color) = solid(stroke.paint())
                {
                    colors.strokes.push(color);
                }
            }
            usvg::Node::Text(text) => {
                let behind = colors.behind(text.abs_bounding_box());
                for chunk in text.chunks() {
                    for span in chunk.spans() {
                        if let Some(fill) = span.fill()
                            && fill.opacity().get() > 0.0
                            && let Some(color) = solid(fill.paint())
                        {
                            let content = chunk
                                .text()
                                .get(span.start()..span.end())
                                .unwrap_or_default()
                                .to_string();
                            colors.texts.push(PaintedText {
                                content,
                                fill: color,
                                behind,
                            });
                        }
                    }
                }
            }
            usvg::Node::Image(_) => {}
        }
    }
}

fn relative_luminance([red, green, blue]: [u8; 3]) -> f32 {
    let linear = |channel: u8| {
        let channel = channel as f32 / 255.0;
        if channel <= 0.04045 {
            channel / 12.92
        } else {
            ((channel + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(red) + 0.7152 * linear(green) + 0.0722 * linear(blue)
}

fn contrast(first: [u8; 3], second: [u8; 3]) -> f32 {
    let (first, second) = (relative_luminance(first), relative_luminance(second));
    (first.max(second) + 0.05) / (first.min(second) + 0.05)
}

fn rgb_bytes(color: Hsla) -> [u8; 3] {
    let color = gpui::Rgba::from(color);
    [color.r, color.g, color.b].map(|channel| (channel * 255.0).round() as u8)
}

fn background_of(theme: &MermaidTheme) -> [u8; 3] {
    rgb_bytes(theme.background)
}

/// Text must stand out from the shape or the preview background it is drawn on,
/// and on a dark theme no line may be darker than the background — merman's
/// light-mode defaults (black markers, black tree lines, `#444444` C4
/// relations) are exactly what disappeared before these kinds were themed.
#[test]
fn newer_diagrams_stay_readable_on_light_and_dark_themes() {
    let mut problems = Vec::new();
    for (theme_name, theme) in both_themes() {
        let background = background_of(&theme);
        for (name, _) in NEWER_DIAGRAMS {
            let svg = render_newer(name, theme_name, &theme);
            let mut colors = PaintedColors::new(background);
            collect_colors(parse_with_fonts(&svg).root(), 1.0, &mut colors);
            assert!(
                !colors.texts.is_empty(),
                "{name} ({theme_name}) should draw some text"
            );

            for PaintedText {
                content,
                fill,
                behind,
            } in &colors.texts
            {
                let ratio = contrast(*fill, *behind);
                if ratio < 3.0 {
                    problems.push(format!(
                        "{name} ({theme_name}): text {content:?} in {fill:02x?} on {behind:02x?} has contrast {ratio:.2}"
                    ));
                }
            }
            if theme.dark_mode {
                for stroke in &colors.strokes {
                    if relative_luminance(*stroke) < relative_luminance(background) {
                        problems.push(format!(
                            "{name} ({theme_name}): a line in {stroke:02x?} is darker than the background"
                        ));
                    }
                }
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn c4_relations_and_boundaries_use_the_theme_instead_of_fixed_gray() {
    for (theme_name, theme) in both_themes() {
        for name in [
            "c4-context",
            "c4-container",
            "c4-component",
            "c4-dynamic",
            "c4-deployment",
        ] {
            let svg = render_newer(name, theme_name, &theme);
            assert!(
                !svg.contains("#444444"),
                "{name} ({theme_name}) still draws in C4's fixed gray"
            );
        }
    }
}

#[test]
fn c4_keeps_colors_the_diagram_sets_itself() {
    let source = "C4Context\n    Person(a, \"A\")\n    System(b, \"B\")\n    Rel(a, b, \"uses\")\n    UpdateRelStyle(a, b, $textColor=\"#ff0000\", $lineColor=\"#00ff00\")";
    let svg = mermaid_render::render_to_svg(source, &dark_theme(), &svg_renderer())
        .expect("render failed");
    assert!(svg.contains("#ff0000"), "{svg}");
    assert!(svg.contains("#00ff00"), "{svg}");
}

#[test]
fn sankey_nodes_keep_their_colors_and_links_stay_visible_on_dark() {
    for (theme_name, theme) in both_themes() {
        let svg = render_newer("sankey", theme_name, &theme);
        let mut colors = PaintedColors::new(background_of(&theme));
        collect_colors(parse_with_fonts(&svg).root(), 1.0, &mut colors);
        let node_fills = colors
            .shapes
            .iter()
            .map(|(_, fill, _)| *fill)
            .collect::<std::collections::HashSet<_>>();
        assert!(
            node_fills.len() >= 4,
            "{theme_name}: each of the four nodes should keep its own color: {node_fills:02x?}"
        );
        // Multiplied links vanish on a dark background, and links drawn after
        // the labels would veil them.
        assert!(!svg.contains("multiply"), "{theme_name}: {svg}");
        let links = svg.find("class=\"links\"");
        let labels = svg.find("class=\"node-labels\"");
        assert!(
            links.is_some() && links < labels,
            "{theme_name}: the links should be drawn below the labels: {svg}"
        );
        let document = usvg::roxmltree::Document::parse(&svg).expect("the SVG should parse");
        let link_opacity = document
            .descendants()
            .find(|node| node.attribute("class") == Some("links"))
            .and_then(|links| links.attribute("stroke-opacity"))
            .and_then(|opacity| opacity.parse::<f32>().ok())
            .expect("the links should have an opacity");
        let background = background_of(&theme);
        for stop in document
            .descendants()
            .filter(|node| node.has_tag_name("stop"))
        {
            let color = stop
                .attribute("stop-color")
                .and_then(|color| u32::from_str_radix(color.trim_start_matches('#'), 16).ok())
                .expect("a link's color should be in hex");
            let mut drawn = background.map(f32::from);
            for (channel, link) in drawn.iter_mut().zip([color >> 16, color >> 8, color]) {
                *channel += ((link & 0xff) as f32 - *channel) * link_opacity;
            }
            let drawn = drawn.map(|channel| channel.round() as u8);
            assert!(
                contrast(drawn, background) > 1.2,
                "{theme_name}: a link in {drawn:02x?} vanishes on {background:02x?}"
            );
        }
    }
}

#[test]
fn treemap_labels_follow_the_theme_but_keep_class_def_colors() {
    let source = "treemap-beta\n\"Products\"\n    \"Electronics\":::whiteText\n        \"Phones\": 40\n    \"Furniture\"\n        \"Chairs\": 25\n\nclassDef whiteText fill:#2c3e50,color:#ffffff;";
    for (theme_name, theme) in both_themes() {
        let svg =
            mermaid_render::render_to_svg(source, &theme, &svg_renderer()).expect("render failed");
        let mut colors = PaintedColors::new(background_of(&theme));
        collect_colors(parse_with_fonts(&svg).root(), 1.0, &mut colors);
        let fill_of = |label: &str| {
            colors
                .texts
                .iter()
                .find(|text| text.content == label)
                .unwrap_or_else(|| panic!("{theme_name}: {label} should be drawn"))
                .fill
        };
        assert_eq!(
            fill_of("Furniture"),
            rgb_bytes(theme.text),
            "{theme_name}: an unstyled label should use the theme text color"
        );
        assert_eq!(
            fill_of("Electronics"),
            [0xff, 0xff, 0xff],
            "{theme_name}: the classDef color must still win"
        );
    }
}

#[test]
fn event_modeling_boxes_are_tinted_for_the_theme() {
    let svg = render_newer("eventmodeling", "dark", &dark_theme());
    for pastel in ["#bcd6fe", "#ffb778", "#d3f1a2", "rgb(250,250,250)"] {
        assert!(
            !svg.contains(pastel),
            "the light-mode default {pastel} should not be used on a dark theme"
        );
    }
}

fn svg_renderer() -> SvgRenderer {
    test_svg_renderer().clone()
}
