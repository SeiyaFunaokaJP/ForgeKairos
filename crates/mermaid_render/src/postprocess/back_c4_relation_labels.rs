//! Puts a box in the diagram's background color behind the labels of C4
//! relationships.
//!
//! Mermaid starts such a label at the middle of its line, so the label of a
//! line between two neighboring boxes runs into the second box, whose fill can
//! have the same lightness as the text:
//!
//! ```xml
//! <g>
//!   <path d="M416 592 Q441 594 516 596" marker-end="url(#merman-1-arrowhead-1)"/>
//!   <text x="514" y="594" style="text-anchor:middle;font-size:16px;…">
//!     <tspan dy="0">reads and writes</tspan>
//!   </text>
//! </g>
//! ```
//!
//! Each line of a label is a `<text>` of its own. The technology line can start
//! less than a line below the one before, so a box begins where the one above
//! it ends instead of covering that text.

use std::collections::VecDeque;

use anyhow::Result;
use gpui::{Hsla, SvgRenderer, SvgTextFont};
use quick_xml::XmlVersion;
use quick_xml::events::{BytesStart, Event};

use crate::MermaidTheme;

const LINE_HEIGHT: f64 = 16.0;
const FONT_SIZE: f32 = 16.0;
const HORIZONTAL_PADDING: f64 = 2.0;

struct BackRelationLabels<'a, 'b, I> {
    inner: I,
    theme: &'b MermaidTheme,
    svg_renderer: &'b SvgRenderer,
    is_c4: bool,
    /// Whether the last `<path>` was a relationship's line, which its labels
    /// follow as siblings.
    after_relation_line: bool,
    /// The bottom of the last box behind the same relationship's label.
    previous_bottom: Option<f64>,
    label: Option<Label<'a>>,
    pending: VecDeque<Event<'a>>,
}

/// A label that has been read up to somewhere before its `</text>`.
struct Label<'a> {
    center_x: f64,
    center_y: f64,
    italic: bool,
    /// The families the label itself asks for. The theme's own list lacks the
    /// generic family merman adds, and which font stands in for one that is not
    /// installed depends on it.
    font_family: Option<String>,
    text: String,
    events: Vec<Event<'a>>,
}

fn attribute(element: &BytesStart<'_>, name: &str) -> Result<Option<String>> {
    Ok(match element.try_get_attribute(name)? {
        Some(attribute) => Some(
            attribute
                .normalized_value(XmlVersion::Implicit1_0)?
                .into_owned(),
        ),
        None => None,
    })
}

fn font_family_of(style: &str) -> Option<&str> {
    style.split(';').find_map(|declaration| {
        let (name, value) = declaration.split_once(':')?;
        (name.trim() == "font-family").then(|| value.trim())
    })
}

fn number(element: &BytesStart<'_>, name: &str) -> Result<Option<f64>> {
    Ok(attribute(element, name)?.and_then(|value| value.trim().parse().ok()))
}

fn is_relation_line(element: &BytesStart<'_>) -> Result<bool> {
    for name in ["marker-end", "marker-start"] {
        if attribute(element, name)?
            .is_some_and(|marker| marker.contains("-arrowhead") || marker.contains("-arrowend"))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn hex(color: Hsla) -> String {
    let color = gpui::Rgba::from(color);
    let [red, green, blue] =
        [color.r, color.g, color.b].map(|channel| (channel.clamp(0.0, 1.0) * 255.0).round() as u8);
    format!("#{red:02x}{green:02x}{blue:02x}")
}

impl<'a, I> BackRelationLabels<'a, '_, I> {
    fn process_event(&mut self, event: Event<'a>) -> Result<()> {
        if let Some(label) = self.label.as_mut() {
            match &event {
                Event::Start(element) if element.name().as_ref() == b"tspan" => {
                    label.center_y += number(element, "dy")?.unwrap_or(0.0);
                }
                Event::Text(text) => label.text.push_str(&text.decode()?),
                Event::GeneralRef(reference) => {
                    if let Some(character) = reference.resolve_char_ref()? {
                        label.text.push(character);
                    } else if let Some(text) =
                        quick_xml::escape::resolve_predefined_entity(&reference.decode()?)
                    {
                        label.text.push_str(text);
                    }
                }
                _ => {}
            }
            let ends = matches!(&event, Event::End(element) if element.name().as_ref() == b"text");
            label.events.push(event);
            if ends && let Some(label) = self.label.take() {
                self.finish_label(label)?;
            }
            return Ok(());
        }

        match &event {
            Event::Start(element) if element.name().as_ref() == b"svg" => {
                self.is_c4 |=
                    attribute(element, "aria-roledescription")?.is_some_and(|role| role == "c4");
            }
            Event::Start(element) | Event::Empty(element)
                if self.is_c4 && element.name().as_ref() == b"path" =>
            {
                self.after_relation_line = is_relation_line(element)?;
                self.previous_bottom = None;
            }
            Event::Start(element)
                if self.after_relation_line && element.name().as_ref() == b"text" =>
            {
                if let (Some(center_x), Some(center_y)) =
                    (number(element, "x")?, number(element, "y")?)
                {
                    self.label = Some(Label {
                        center_x,
                        center_y,
                        italic: attribute(element, "font-style")?
                            .is_some_and(|style| style == "italic"),
                        font_family: attribute(element, "style")?
                            .and_then(|style| font_family_of(&style).map(str::to_owned)),
                        text: String::new(),
                        events: vec![event],
                    });
                    return Ok(());
                }
            }
            Event::End(element) if element.name().as_ref() == b"g" => {
                self.after_relation_line = false;
            }
            _ => {}
        }
        self.pending.push_back(event);
        Ok(())
    }

    fn finish_label(&mut self, label: Label<'a>) -> Result<()> {
        let text = label.text.trim();
        if !text.is_empty() {
            let width = f64::from(
                self.svg_renderer.measure_text_width(
                    text,
                    &SvgTextFont {
                        family: label
                            .font_family
                            .as_deref()
                            .unwrap_or(&self.theme.font_family),
                        size: FONT_SIZE,
                        weight: "500",
                        style: if label.italic { "italic" } else { "normal" },
                    },
                )?,
            ) + 2.0 * HORIZONTAL_PADDING;
            let bottom = label.center_y + LINE_HEIGHT / 2.0;
            let mut top = label.center_y - LINE_HEIGHT / 2.0;
            if let Some(previous_bottom) = self.previous_bottom.replace(bottom)
                && previous_bottom < bottom
            {
                top = top.max(previous_bottom);
            }
            let mut background = BytesStart::new("rect");
            for (name, value) in [
                ("x", label.center_x - width / 2.0),
                ("y", top),
                ("width", width),
                ("height", bottom - top),
            ] {
                background.push_attribute((name, value.to_string().as_str()));
            }
            background.push_attribute(("fill", hex(self.theme.background).as_str()));
            self.pending.push_back(Event::Empty(background));
        }
        self.pending.extend(label.events);
        Ok(())
    }
}

impl<'a, I: Iterator<Item = Result<Event<'a>>>> Iterator for BackRelationLabels<'a, '_, I> {
    type Item = Result<Event<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Some(Ok(event));
            }
            let event = match self.inner.next() {
                Some(Ok(event)) => event,
                Some(Err(error)) => return Some(Err(error)),
                None => {
                    self.pending.extend(self.label.take()?.events);
                    continue;
                }
            };
            if let Err(error) = self.process_event(event) {
                return Some(Err(error));
            }
        }
    }
}

pub(super) fn process<'a, 'b>(
    events: impl Iterator<Item = Result<Event<'a>>> + 'b,
    theme: &'b MermaidTheme,
    svg_renderer: &'b SvgRenderer,
) -> impl Iterator<Item = Result<Event<'a>>> + 'b
where
    'a: 'b,
{
    BackRelationLabels {
        inner: events,
        theme,
        svg_renderer,
        is_c4: false,
        after_relation_line: false,
        previous_bottom: None,
        label: None,
        pending: VecDeque::new(),
    }
}

#[cfg(test)]
mod tests {
    use crate::{MermaidTheme, render_to_svg};

    /// The boxes drawn right before a relationship's label, with the label.
    fn backed_labels(source: &str) -> Vec<([f64; 4], String)> {
        backed_labels_with_theme(source, &MermaidTheme::default())
    }

    fn backed_labels_with_theme(source: &str, theme: &MermaidTheme) -> Vec<([f64; 4], String)> {
        let svg = render_to_svg(source, theme, crate::test_svg_renderer()).expect("render failed");
        let document = usvg::roxmltree::Document::parse(&svg).expect("the SVG should parse");
        document
            .descendants()
            .filter(|node| node.has_tag_name("text"))
            .filter_map(|text| {
                let background = text.prev_sibling_element()?;
                if !background.has_tag_name("rect")
                    || background.attribute("fill") != Some("#ffffff")
                {
                    return None;
                }
                let rect = ["x", "y", "width", "height"].map(|name| {
                    background
                        .attribute(name)
                        .unwrap_or("0")
                        .parse()
                        .unwrap_or(0.0)
                });
                let content = text
                    .descendants()
                    .filter_map(|node| node.is_text().then(|| node.text()).flatten())
                    .collect::<String>();
                Some((rect, content))
            })
            .collect()
    }

    #[test]
    fn every_line_of_a_relation_label_gets_its_own_box() {
        let labels = backed_labels(
            "C4Container\n    title T\n    Person(c, \"C\")\n    Container(web, \"Web\", \"Rust\", \"x\")\n    ContainerDb(db, \"DB\", \"SQLite\")\n    Rel(c, web, \"R&D one<br>two\", \"HTTPS\")\n    BiRel(web, db, \"both\")\n    Rel_Back(db, c, \"back\")",
        );
        let contents = labels
            .iter()
            .map(|(_, content)| content.trim())
            .collect::<Vec<_>>();
        assert_eq!(contents, ["R&D one", "two", "[HTTPS]", "both", "back"]);
        for pair in labels.windows(2) {
            let [(first, _), (second, _)] = pair else {
                continue;
            };
            assert!(
                first[1] + first[3] <= second[1] + 0.01
                    || first[0] + first[2] <= second[0]
                    || second[0] + second[2] <= first[0]
                    || second[1] + second[3] <= first[1],
                "a box should not cover the line before it: {labels:?}"
            );
        }
        for (rect, content) in &labels {
            assert!(
                rect[2] > 8.0 * content.trim().len() as f64 * 0.5,
                "{labels:?}"
            );
        }
    }

    /// `.SystemUIFont` reaches a diagram as "system-ui", which is not the name
    /// of an installed font, so the label is drawn in a stand-in.
    #[test]
    fn a_box_is_as_wide_as_the_font_the_label_is_drawn_in() {
        let theme = MermaidTheme {
            font_family: "system-ui".to_string(),
            ..MermaidTheme::default()
        };
        let labels = backed_labels_with_theme(
            "C4Context\n    Person(a, \"A\")\n    Person(b, \"B\")\n    Rel(a, b, \"reads and writes\")",
            &theme,
        );
        let [(rect, content)] = labels.as_slice() else {
            panic!("expected one label: {labels:?}");
        };
        let drawn = crate::test_svg_renderer()
            .measure_text_width(
                content.trim(),
                &gpui::SvgTextFont {
                    family: "system-ui, sans-serif",
                    size: super::FONT_SIZE,
                    weight: "500",
                    style: "normal",
                },
            )
            .expect("the label should be measurable");
        let expected = f64::from(drawn) + 2.0 * super::HORIZONTAL_PADDING;
        assert!(
            (rect[2] - expected).abs() < 0.01,
            "the box is {}px wide, the label needs {expected}px",
            rect[2]
        );
    }

    #[test]
    fn an_empty_relation_label_and_other_kinds_get_no_box() {
        assert!(
            backed_labels(
                "C4Context\n    Person(a, \"A\")\n    Person(b, \"B\")\n    Rel(a, b, \"\")"
            )
            .is_empty()
        );
        assert!(backed_labels("sequenceDiagram\n    A->>B: hello").is_empty());
    }
}
