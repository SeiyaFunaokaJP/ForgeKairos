//! Post-processing of [`merman`]-produced SVGs: reading where the nodes and
//! labels are, and the few corrections merman's own theme does not cover.
//!
//! Each submodule is a specific pass that tweaks the SVG event iterator in a particular way.
//!
//! We always produce and consume [`Event`]s with a short lifetime.
//! [`Event<'a>`] is backed internally by a [`Cow<'a, [u8]>`](std::borrow::Cow),
//! so we don't have lifetime issues when we need to mutate the text in an
//! [`Event`], but also don't force allocating a new [`String`] each time.
//!
//! Many modules contain internal structs that implement [`Iterator`] to make
//! reasoning about lifetimes simpler, but these are private implementation
//! details.

mod center_edge_labels;
mod collect_geometry;
#[cfg(test)]
mod collect_geometry_class_tests;

use std::cell::RefCell;
use std::rc::Rc;

use anyhow::{Context as _, Result};
use quick_xml::events::Event;
use quick_xml::{Reader, XmlVersion};

use crate::{DiagramGeometry, MermaidTheme};

pub(super) fn postprocess(svg: &str, theme: &MermaidTheme) -> Result<(String, DiagramGeometry)> {
    let svg_id = extract_svg_id(svg);

    let mut reader = Reader::from_str(svg);
    reader.config_mut().check_end_names = false;
    let events = ReaderIter::new(reader);
    let events = center_edge_labels::process(events);
    // Geometry is read after the edge labels have been recentered, so the boxes
    // it reports are the ones that actually get painted.
    let geometry = Rc::new(RefCell::new(DiagramGeometry::default()));
    let events = collect_geometry::process(events, &svg_id, geometry.clone());

    let mut writer = quick_xml::Writer::new(Vec::with_capacity(svg.len()));
    for event in events {
        writer.write_event(event?)?;
    }
    let mut svg =
        String::from_utf8(writer.into_inner()).context("SVG output is not valid UTF-8")?;
    // Sankey links are multiplied onto the background, which turns them black
    // on a dark theme. They are also drawn after the node labels, so a plain
    // blend would veil the light label text; screen only ever lightens it.
    if theme.dark_mode && svg.contains("aria-roledescription=\"sankey\"") {
        for multiply in ["mix-blend-mode:multiply", "mix-blend-mode: multiply"] {
            svg = svg.replace(multiply, "mix-blend-mode:screen");
        }
    }
    Ok((svg, geometry.take()))
}

fn extract_svg_id(svg: &str) -> String {
    let mut reader = Reader::from_str(svg);
    reader.config_mut().check_end_names = false;
    for event in ReaderIter::new(reader) {
        let Ok(Event::Start(e) | Event::Empty(e)) = event else {
            continue;
        };
        if e.name().as_ref() == b"svg" {
            return e
                .try_get_attribute("id")
                .ok()
                .flatten()
                .and_then(|a| a.normalized_value(XmlVersion::Implicit1_0).ok())
                .map(|v| v.into_owned())
                .unwrap_or_default();
        }
    }
    String::new()
}

struct ReaderIter<'a> {
    reader: Reader<&'a [u8]>,
    done: bool,
}

impl<'a> ReaderIter<'a> {
    fn new(reader: Reader<&'a [u8]>) -> Self {
        Self {
            reader,
            done: false,
        }
    }
}

impl<'a> Iterator for ReaderIter<'a> {
    type Item = Result<Event<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.reader.read_event() {
            Ok(Event::Eof) => {
                self.done = true;
                None
            }
            Ok(event) => Some(Ok(event)),
            Err(e) => {
                self.done = true;
                Some(Err(e.into()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{MermaidTheme, render_to_svg};

    /// State and ER diagrams carry the font family in the `style` attribute of
    /// every `<text>`. `merman` 0.7 dropped the `;` of an escaped closing quote
    /// there, which left an SVG no XML parser accepts.
    #[test]
    fn a_font_family_that_ends_with_a_quoted_name_still_renders() {
        for source in [
            "stateDiagram-v2\n    [*] --> Idle\n    Idle --> [*]",
            "erDiagram\n    CUSTOMER ||--o{ ORDER : places",
            "flowchart TD\n    A[開始] --> B[終了]",
        ] {
            for font_family in [
                "Inter, sans-serif, \"Noto Color Emoji\", \"Segoe UI Emoji\"",
                "\"Segoe UI\"",
                "Zed Plex Sans, sans-serif",
                "Inter, \"Noto Sans JP\"",
            ] {
                let theme = MermaidTheme {
                    font_family: font_family.to_string(),
                    ..MermaidTheme::default()
                };
                let svg = render_to_svg(source, &theme, crate::test_svg_renderer()).unwrap_or_else(
                    |error| panic!("`{source}` should render with {font_family:?}: {error:#}"),
                );
                if let Err(error) = usvg::roxmltree::Document::parse(&svg) {
                    panic!("the SVG should parse back with {font_family:?}: {error}\n{svg}");
                }
                let first_family = font_family
                    .split(',')
                    .next()
                    .unwrap_or_default()
                    .trim_matches('"');
                assert!(
                    svg.contains(first_family),
                    "the font family should reach the SVG with {font_family:?}"
                );
            }
        }
    }
}
