use std::io::BufRead;

use hashbrown::HashMap;
use nusamai_citygml::{namespace::GML31_NS, ParseError};
use quick_xml::{events::Event, name::ResolveResult::Bound};

#[derive(Debug)]
pub struct Definition {
    value: String,
}

impl Definition {
    pub fn value(&self) -> &str {
        &self.value
    }
}

fn expect_text<R: BufRead>(
    reader: &mut quick_xml::NsReader<R>,
    buf: &mut Vec<u8>,
    allow_empty: bool,
) -> Result<String, ParseError> {
    // Since quick-xml 0.38, a text containing `&name;` comes as several events, and
    // `trim_text` would trim each piece (`A &amp; B` -> `A&amp;B`). Read the pieces
    // untrimmed and trim the joined text instead, as quick-xml 0.37 did.
    reader.config_mut().trim_text(false);
    let mut raw = Vec::new();
    let result = read_text_into(reader, buf, &mut raw);
    reader.config_mut().trim_text(true);
    result?;

    let s = std::str::from_utf8(raw.trim_ascii())
        .map_err(|e| ParseError::InvalidValue(format!("Invalid UTF-8 found: {e:?}")))?;
    if s.is_empty() && !allow_empty {
        return Err(ParseError::SchemaViolation(
            "Text content is expected, but an empty string is found.".into(),
        ));
    }
    Ok(s.to_string())
}

/// Reads text up to the end of the current element into `out`, untrimmed.
fn read_text_into<R: BufRead>(
    reader: &mut quick_xml::NsReader<R>,
    buf: &mut Vec<u8>,
    out: &mut Vec<u8>,
) -> Result<(), ParseError> {
    loop {
        match reader.read_event_into(buf) {
            Ok(Event::Start(start)) => {
                return Err(ParseError::SchemaViolation(format!(
                    "Text content is expected, but a <{}> is found.",
                    String::from_utf8_lossy(start.local_name().as_ref())
                )));
            }
            Ok(Event::Text(text)) => out.extend_from_slice(text.as_ref()),
            // Since quick-xml 0.38, `&name;` is reported as its own event instead of
            // being part of `Text`. Re-append it verbatim, as 0.37 returned it.
            Ok(Event::GeneralRef(r)) => {
                out.push(b'&');
                out.extend_from_slice(r.as_ref());
                out.push(b';');
            }
            Ok(Event::End(_)) => return Ok(()),
            Err(e) => return Err(e.into()),
            _ => (),
        }
    }
}

/// Returns `None` if the definition has no name
fn parse_definition<R: BufRead>(
    reader: &mut quick_xml::NsReader<R>,
    buf: &mut Vec<u8>,
    buf2: &mut Vec<u8>,
) -> Result<Option<(String, Definition)>, ParseError> {
    let mut depth = 1;
    let mut identifier = None;
    let mut value = None;
    loop {
        match reader.read_event_into(buf) {
            Ok(Event::Start(start)) => {
                depth += 1;
                let (nsres, localname) = reader.resolver().resolve_element(start.name());
                match (depth, nsres, localname.as_ref()) {
                    (2, Bound(GML31_NS), b"name") => {
                        // an empty name is treated as no name
                        identifier = Some(expect_text(reader, buf, true)?);
                        depth -= 1;
                    }
                    (2, Bound(GML31_NS), b"description") => {
                        // gml:description is an xs:string, so it can be empty
                        value = Some(expect_text(reader, buf, true)?);
                        depth -= 1;
                    }
                    _ => {
                        reader.read_to_end_into(start.name(), buf2)?;
                        depth -= 1;
                    }
                }
            }
            Ok(Event::End(_)) => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            Ok(Event::Eof) => {
                return Err(ParseError::SchemaViolation(
                    "Unexpected EOF while parsing a definition.".into(),
                ));
            }
            Ok(_) => {}
            Err(e) => return Err(e.into()),
        }
    }

    match (identifier.filter(|name| !name.is_empty()), value) {
        (None, _) => Ok(None),
        (Some(key), Some(value)) => Ok(Some((key, Definition { value }))),
        (Some(_), None) => Err(ParseError::SchemaViolation(
            "<description> is required in a code definition.".into(),
        )),
    }
}

pub fn parse_dictionary<R: BufRead>(
    src_reader: R,
) -> Result<HashMap<String, Definition>, ParseError> {
    let mut reader = quick_xml::NsReader::from_reader(src_reader);
    let config = reader.config_mut();
    config.trim_text(true);
    config.expand_empty_elements = true;

    let mut depth = 0;
    let mut buf = Vec::new();
    let mut buf2 = Vec::new();
    let mut definitions = HashMap::default();
    let mut dictionary_name = String::new();
    let mut unnamed_ids = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(start)) => {
                depth += 1;
                let (nsres, localname) = reader.resolver().resolve_element(start.name());
                match (depth, nsres, localname.as_ref()) {
                    (1, Bound(GML31_NS), b"Dictionary") => {}
                    (1, _, _) => {
                        return Err(ParseError::SchemaViolation(format!(
                            "<Dictionary> is expected, but found {}",
                            String::from_utf8_lossy(localname.as_ref())
                        )))
                    }
                    (2, Bound(GML31_NS), b"name") => {
                        dictionary_name = expect_text(&mut reader, &mut buf, false)?;
                        depth -= 1;
                    }
                    (2, Bound(GML31_NS), b"dictionaryEntry") => {}
                    (3, Bound(GML31_NS), b"Definition") => {
                        let id = start
                            .attributes()
                            .flatten()
                            .find(|attr| attr.key.local_name().as_ref() == b"id")
                            .map(|attr| String::from_utf8_lossy(&attr.value).into_owned());
                        match parse_definition(&mut reader, &mut buf, &mut buf2)? {
                            Some((key, definition)) => {
                                definitions.insert(key, definition);
                            }
                            None => unnamed_ids.push(id.unwrap_or_default()),
                        }
                        depth -= 1;
                    }
                    _ => {
                        reader.read_to_end_into(start.name(), &mut buf2)?;
                        depth -= 1;
                    }
                }
            }
            Ok(Event::End(_)) => {
                depth -= 1;
            }
            Ok(Event::Eof) => {
                if !unnamed_ids.is_empty() {
                    log::warn!(
                        "Skipped {} code definitions without a name in dictionary {dictionary_name:?}: {unnamed_ids:?}",
                        unnamed_ids.len()
                    );
                }
                return Ok(definitions);
            }
            Ok(_) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::BufReader;

    use super::*;

    #[test]
    fn parse_example() {
        const EXAMPLE_1: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
            <gml:Dictionary xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:gml="http://www.opengis.net/gml" xsi:schemaLocation="http://www.opengis.net/gml http://schemas.opengis.net/gml/3.1.1/profiles/SimpleDictionary/1.0.0/gmlSimpleDictionaryProfile.xsd" gml:id="xxxxx">
                <gml:name>Test_test</gml:name>
                <gml:dictionaryEntry>
                    <gml:Definition gml:id="id1">
                        <gml:description>業務施設</gml:description>
                        <gml:name>401</gml:name>
                        <gml:unsupportedTag>401</gml:unsupportedTag>
                        <gml:unsupportedTag>401</gml:unsupportedTag>
                        <gml:unsupportedTag>401</gml:unsupportedTag>
                    </gml:Definition>
                </gml:dictionaryEntry>
                <gml:dictionaryEntry>
                    <gml:Definition gml:id="id2">
                        <gml:description>商業施設</gml:description>
                        <gml:name>402</gml:name>
                    </gml:Definition>
                </gml:dictionaryEntry>
                <gml:dictionaryEntry>
                    <gml:Definition gml:id="id5">
                        <gml:description>住宅</gml:description>
                        <gml:name>411</gml:name>
                    </gml:Definition>
                </gml:dictionaryEntry>
                <gml:dictionaryEntry>
                    <gml:Definition gml:id="id17">
                        <gml:description>その他</gml:description>
                        <gml:name>454</gml:name>
                    </gml:Definition>
                </gml:dictionaryEntry>
                <gml:dictionaryEntry>
                    <gml:Definition gml:id="id18">
                        <gml:description>不明</gml:description>
                        <gml:name>461</gml:name>
                    </gml:Definition>
                </gml:dictionaryEntry>
            </gml:Dictionary>
        "#;

        let reader = BufReader::new(std::io::Cursor::new(EXAMPLE_1));
        let definitions = parse_dictionary(reader).unwrap();
        assert_eq!(definitions.len(), 5);
        assert_eq!(definitions.get("401").unwrap().value(), "業務施設");
        assert_eq!(definitions.get("454").unwrap().value(), "その他");
        assert_eq!(definitions.get("461").unwrap().value(), "不明");

        // Should not be found
        assert!(definitions.get("123").is_none()); // not exists
        assert!(definitions.get("不明").is_none()); // not exists
        assert!(definitions.get("業務施設").is_none()); // not exists
    }

    #[test]
    fn empty_description() {
        const EXAMPLE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
            <gml:Dictionary xmlns:gml="http://www.opengis.net/gml" gml:id="xxxxx">
                <gml:name>Test_test</gml:name>
                <gml:dictionaryEntry>
                    <gml:Definition gml:id="id1">
                        <gml:description>非該当</gml:description>
                        <gml:name>0</gml:name>
                    </gml:Definition>
                </gml:dictionaryEntry>
                <gml:dictionaryEntry>
                    <gml:Definition gml:id="id2">
                        <gml:description></gml:description>
                        <gml:name>1</gml:name>
                    </gml:Definition>
                </gml:dictionaryEntry>
            </gml:Dictionary>
        "#;

        let reader = BufReader::new(std::io::Cursor::new(EXAMPLE));
        let definitions = parse_dictionary(reader).unwrap();
        assert_eq!(definitions.get("0").unwrap().value(), "非該当");
        assert_eq!(definitions.get("1").unwrap().value(), "");
    }

    #[test]
    fn entity_refs_are_kept_verbatim() {
        // Entity references are kept as-is and only the whole text is trimmed,
        // as with quick-xml 0.37 (ideographic spaces are not trimmed).
        const EXAMPLE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
            <gml:Dictionary xmlns:gml="http://www.opengis.net/gml" gml:id="xxxxx">
                <gml:name>A &amp; B</gml:name>
                <gml:dictionaryEntry>
                    <gml:Definition gml:id="id1">
                        <gml:description>  道路 &amp; 鉄道  </gml:description>
                        <gml:name>&lt;1&gt;</gml:name>
                    </gml:Definition>
                </gml:dictionaryEntry>
                <gml:dictionaryEntry>
                    <gml:Definition gml:id="id2">
                        <gml:description>　全角　</gml:description>
                        <gml:name>2</gml:name>
                    </gml:Definition>
                </gml:dictionaryEntry>
            </gml:Dictionary>
        "#;

        let reader = BufReader::new(std::io::Cursor::new(EXAMPLE));
        let definitions = parse_dictionary(reader).unwrap();
        assert_eq!(
            definitions.get("&lt;1&gt;").unwrap().value(),
            "道路 &amp; 鉄道"
        );
        assert_eq!(definitions.get("2").unwrap().value(), "　全角　");
    }

    #[test]
    fn unnamed_definitions_are_skipped() {
        const EXAMPLE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
            <gml:Dictionary xmlns:gml="http://www.opengis.net/gml" gml:id="xxxxx">
                <gml:name>Test_test</gml:name>
                <gml:dictionaryEntry>
                    <gml:Definition gml:id="id1">
                        <gml:description>業務施設</gml:description>
                        <gml:name>401</gml:name>
                    </gml:Definition>
                </gml:dictionaryEntry>
                <gml:dictionaryEntry>
                    <gml:Definition gml:id="id2">
                        <gml:description></gml:description>
                        <gml:name></gml:name>
                    </gml:Definition>
                </gml:dictionaryEntry>
                <gml:dictionaryEntry>
                    <gml:Definition gml:id="id3">
                        <gml:description>商業施設</gml:description>
                    </gml:Definition>
                </gml:dictionaryEntry>
            </gml:Dictionary>
        "#;

        let reader = BufReader::new(std::io::Cursor::new(EXAMPLE));
        let definitions = parse_dictionary(reader).unwrap();
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions.get("401").unwrap().value(), "業務施設");
    }

    #[test]
    fn broken_1() {
        // lack of description tag
        const BROKEN: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
            <gml:Dictionary xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:gml="http://www.opengis.net/gml" xsi:schemaLocation="http://www.opengis.net/gml http://schemas.opengis.net/gml/3.1.1/profiles/SimpleDictionary/1.0.0/gmlSimpleDictionaryProfile.xsd" gml:id="xxxxx">
                <gml:name>Test_test</gml:name>
                <gml:dictionaryEntry>
                    <gml:Definition gml:id="id1">
                        <gml:name>401</gml:name>
                    </gml:Definition>
                </gml:dictionaryEntry>
            </gml:Dictionary>
        "#;

        let reader = BufReader::new(std::io::Cursor::new(BROKEN));
        parse_dictionary(reader).unwrap_err();
    }

    #[test]
    fn broken_3() {
        // gml:description should only have text content
        const BROKEN: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
            <gml:Dictionary xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:gml="http://www.opengis.net/gml" xsi:schemaLocation="http://www.opengis.net/gml http://schemas.opengis.net/gml/3.1.1/profiles/SimpleDictionary/1.0.0/gmlSimpleDictionaryProfile.xsd" gml:id="xxxxx">
                <gml:name>Test_test</gml:name>
                <gml:dictionaryEntry>
                    <gml:Definition gml:id="id1">
                        <gml:description><gml:name></gml:name>業務施設</gml:description>
                        <gml:name>1234</gml:name>
                    </gml:Definition>
                </gml:dictionaryEntry>
            </gml:Dictionary>
        "#;
        let reader = BufReader::new(std::io::Cursor::new(BROKEN));
        parse_dictionary(reader).unwrap_err();
    }

    #[test]
    fn broken_4() {
        // invalid root node
        const BROKEN: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
            <gml:FooBar1234 xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:gml="http://www.opengis.net/gml" xsi:schemaLocation="http://www.opengis.net/gml http://schemas.opengis.net/gml/3.1.1/profiles/SimpleDictionary/1.0.0/gmlSimpleDictionaryProfile.xsd" gml:id="xxxxx">
                <gml:name>Test_test</gml:name>
                <gml:dictionaryEntry>
                    <gml:Definition gml:id="id1">
                        <gml:description>業務施設</gml:description>
                        <gml:name>1234</gml:name>
                    </gml:Definition>
                </gml:dictionaryEntry>
            </gml:FooBar1234>
        "#;
        let reader = BufReader::new(std::io::Cursor::new(BROKEN));
        parse_dictionary(reader).unwrap_err();
    }
}
