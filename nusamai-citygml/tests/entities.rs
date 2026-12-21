//! Text values containing entity references.
//!
//! Since quick-xml 0.38, `&name;` is reported as a separate event instead of
//! being part of the surrounding text. These tests pin the text values the
//! parser returned before that change: entity references are kept verbatim
//! (not expanded), and only the whole value is trimmed, not each piece.

use nusamai_citygml::{CityGmlElement, CityGmlReader, ParseContext};

#[derive(CityGmlElement, Default)]
struct Root {
    #[citygml(path = b"name")]
    names: Vec<String>,
}

fn parse_names(xml: &str) -> Vec<String> {
    let mut xml_reader = quick_xml::NsReader::from_reader(std::io::Cursor::new(xml));
    let context = ParseContext::default();
    let mut citygml_reader = CityGmlReader::new(context);
    let mut st = citygml_reader.start_root(&mut xml_reader).unwrap();
    let mut root = Root::default();
    root.parse(&mut st).unwrap();
    root.names
}

#[test]
fn entity_refs_are_kept_verbatim() {
    let names = parse_names(
        r#"<root>
            <name>A &amp; B</name>
            <name>&lt;tag&gt;</name>
            <name>x&#65;y&#x42;z</name>
            <name>  padded &amp; trimmed  </name>
            <name>&amp;</name>
            <name>plain</name>
        </root>"#,
    );
    assert_eq!(
        names,
        [
            "A &amp; B",
            "&lt;tag&gt;",
            "x&#65;y&#x42;z",
            "padded &amp; trimmed",
            "&amp;",
            "plain",
        ]
    );
}
