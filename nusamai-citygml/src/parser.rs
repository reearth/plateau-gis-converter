use std::{io::BufRead, mem, str};

use once_cell::sync::Lazy;
use quick_xml::{
    events::{BytesStart, Event},
    name::{Namespace, QName, ResolveResult::Bound},
    NsReader,
};
use regex::Regex;
use thiserror::Error;
use url::Url;

use crate::{
    appearance::{TexCoordList, TextureAssociation},
    codelist::{self, CodeResolver},
    geometry::{
        GeometryCollector, GeometryCollectorSnapshot, GeometryParseType, GeometryRef, GeometryRefs,
        GeometryStore, GeometryType, GmlGeometryType, PropertyType,
    },
    namespace::{wellknown_prefix_from_nsres, APP_2_NS, GML31_NS},
    xml_text, CityGmlAttribute, LocalId, SurfaceSpan, XLINK_NS,
};

/// Maximum difference between the first and last UV coords of a ring
/// for them to be treated as the same point
const UV_CLOSING_TOLERANCE: f64 = 1e-6;

static PROPERTY_PATTERN: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"([a-zA-Z0-9:_]+)\[([^\]]+)\]").unwrap());

#[derive(Error, Debug)]
pub enum ParseError {
    #[error("Broken XML: {0}")]
    XmlError(#[from] quick_xml::Error),
    #[error("Invalid structure: {0}")]
    SchemaViolation(String),
    #[error("Invalid value: {0}")]
    InvalidValue(String),
    #[error("Codelist error: {0}")]
    CodelistError(String),
    #[error("canceled")]
    Canceled,
}

impl ParseError {
    /// Whether parsing can continue after skipping the element that caused this error
    pub fn is_recoverable(&self) -> bool {
        matches!(
            self,
            Self::SchemaViolation(_) | Self::InvalidValue(_) | Self::CodelistError(_)
        )
    }
}

pub struct CityGmlReader<'a> {
    state: InternalState<'a>,
}

struct InternalState<'a> {
    /// Buffer holding the current path
    path_buf: Vec<u8>,
    /// Stack of indices of slashes '/' in `path_buf`
    path_stack_indices: Vec<usize>,
    /// General purpose buffer 1
    buf1: Vec<u8>,
    /// General purpose buffer 2
    buf2: Vec<u8>,
    /// Floating-point number buffer
    fp_buf: Vec<f64>,
    /// Data of last start tag
    current_start: Option<BytesStart<'static>>,

    /// Current geometry store
    geometry_collector: GeometryCollector,

    /// URI of the source file
    context: ParseContext<'a>,

    /// Stack of feature IDs and types (elements with gml:id)
    /// Each entry is (feature_id, feature_type, path_depth)
    feature_stack: Vec<(String, String, usize)>,

    /// Cross-file feature xlink:href refs collected during parsing
    /// Each entry is (file_url, gml_id)
    pub pending_feature_hrefs: Vec<(Url, String)>,
}

impl<'a> InternalState<'a> {
    fn new(context: ParseContext<'a>) -> Self {
        Self {
            path_buf: Vec::new(),
            path_stack_indices: Vec::new(),
            buf1: Vec::new(),
            buf2: Vec::new(),
            fp_buf: Vec::new(),
            current_start: None,
            geometry_collector: GeometryCollector::default(),
            context,
            feature_stack: Vec::new(),
            pending_feature_hrefs: Vec::new(),
        }
    }
}

pub struct ParseContext<'a> {
    source_uri: Url,
    code_resolver: &'a dyn CodeResolver,
    lenient: bool,
}

impl<'a> ParseContext<'a> {
    pub fn new(source_uri: Url, code_resolver: &'a dyn CodeResolver) -> Self {
        Self {
            source_uri,
            code_resolver,
            lenient: true,
        }
    }

    /// In lenient mode, a property that fails to parse (e.g. an unknown element,
    /// an invalid value or a broken geometry) is skipped with a warning instead of
    /// failing the whole parse. Broken XML is still an error.
    ///
    /// Lenient mode is the default. Pass `false` to fail on the first error.
    pub fn with_lenient(mut self, lenient: bool) -> Self {
        self.lenient = lenient;
        self
    }

    pub fn lenient(&self) -> bool {
        self.lenient
    }

    pub fn source_url(&self) -> &Url {
        &self.source_uri
    }

    pub fn code_resolver(&self) -> &dyn CodeResolver {
        self.code_resolver
    }
}

impl Default for ParseContext<'_> {
    fn default() -> Self {
        Self {
            source_uri: Url::parse("file:///").unwrap(),
            code_resolver: &codelist::NoopResolver {},
            lenient: true,
        }
    }
}

#[allow(unknown_lints, mismatched_lifetime_syntaxes)]
impl<'a> CityGmlReader<'a> {
    pub fn new(context: ParseContext<'a>) -> Self {
        Self {
            state: InternalState::new(context),
        }
    }

    #[allow(mismatched_lifetime_syntaxes)]
    pub fn start_root<'b: 'a, R: BufRead>(
        &'a mut self,
        reader: &'b mut quick_xml::NsReader<R>,
    ) -> Result<SubTreeReader<'a, 'a, R>, ParseError> {
        let config = reader.config_mut();
        xml_text::configure(config);
        config.expand_empty_elements = true;

        let state = &mut self.state;
        loop {
            match xml_text::read_trimmed_event_into(reader, &mut state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = reader.resolver().resolve_element(start.name());
                    state.path_stack_indices.push(state.path_buf.len());
                    state.path_buf.push(b'/');
                    state.path_buf.extend(wellknown_prefix_from_nsres(&nsres));
                    state.path_buf.extend(localname.as_ref().as_bytes());
                    state.current_start = Some(start.into_owned());
                    return Ok(SubTreeReader {
                        reader,
                        state,
                        path_start: 0,
                    });
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }
}

/// State at the start of a property element, used to skip it in lenient mode
#[doc(hidden)]
pub struct RecoveryPoint {
    depth: usize,
    name: String,
    path: Vec<u8>,
    geometry: GeometryCollectorSnapshot,
    feature_hrefs: usize,
}

pub struct SubTreeReader<'a, 'b, R> {
    reader: &'a mut quick_xml::NsReader<R>,
    state: &'a mut InternalState<'b>,
    path_start: usize,
}

impl<'b, R: BufRead> SubTreeReader<'_, 'b, R> {
    pub fn parse_children(
        &mut self,
        logic: impl FnMut(&mut SubTreeReader<R>) -> Result<(), ParseError>,
    ) -> Result<(), ParseError> {
        // spawn new subtree reader and parse children
        SubTreeReader {
            path_start: self.state.path_buf.len(),
            reader: self.reader,
            state: self.state,
        }
        .parse_children_inner(logic)
    }

    fn parse_children_inner(
        &mut self,
        mut logic: impl FnMut(&mut SubTreeReader<R>) -> Result<(), ParseError>,
    ) -> Result<(), ParseError> {
        loop {
            self.state.current_start = None;
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    let ns = wellknown_prefix_from_nsres(&nsres);

                    // Append "/{ns_prefix}:{localname}" to the path stack
                    self.state
                        .path_stack_indices
                        .push(self.state.path_buf.len());
                    self.state.path_buf.push(b'/');
                    self.state.path_buf.extend(ns);
                    self.state.path_buf.extend(localname.as_ref().as_bytes());

                    // Check if this element has gml:id and push to feature stack
                    let current_depth = self.state.path_stack_indices.len();
                    let feature_id: Option<LocalId> = extract_gmlid(&start, self.reader);

                    if let Some(fid) = feature_id {
                        // This element has gml:id - save it as a feature
                        // ns already includes the colon (e.g., "bldg:")
                        let feature_type = format!(
                            "{}{}",
                            String::from_utf8_lossy(ns),
                            String::from_utf8_lossy(localname.as_ref().as_bytes())
                        );
                        self.state
                            .feature_stack
                            .push((fid.0, feature_type, current_depth));
                    }

                    // save start tag
                    self.state
                        .current_start
                        .clone_from(&Some(start.into_owned()));

                    // Check for cross-file feature xlink:href (element is an empty ref)
                    let cross_file_href = extract_xlink_href(
                        self.state.current_start.as_ref().unwrap(),
                        self.reader,
                        self.state.context.source_url(),
                    )
                    .and_then(|(file_url, id)| file_url.map(|u| (u, id)));

                    if let Some((file_url, id)) = cross_file_href {
                        // must not have both gml:id and cross-file xlink:href or feature_stack will be corrupted
                        if self.state.feature_stack.last().map(|(_, _, d)| *d)
                            == Some(current_depth)
                        {
                            return Err(ParseError::SchemaViolation(format!(
                                "element '{}' has both gml:id and a cross-file xlink:href",
                                String::from_utf8_lossy(&self.state.path_buf)
                            )));
                        }
                        self.state.pending_feature_hrefs.push((file_url, id));
                        self.skip_current_element()?;
                    } else {
                        logic(self)?;
                    }
                }
                Ok(Some(Event::End(_))) => {
                    let popped_depth = self.state.path_stack_indices.len();
                    self.state
                        .path_buf
                        .truncate(self.state.path_stack_indices.pop().unwrap());

                    // Pop from feature stack if this was a feature element
                    if let Some((_, _, depth)) = self.state.feature_stack.last() {
                        if *depth == popped_depth {
                            self.state.feature_stack.pop();
                        }
                    }

                    if self.state.path_buf.len() < self.path_start {
                        return Ok(());
                    }
                }
                Ok(Some(Event::Eof)) => return Ok(()),
                Err(e) => return Err(e.into()),
                _ => (),
            }
        }
    }

    pub fn parse_attributes(
        &mut self,
        mut logic: impl FnMut(&[u8], &[u8], &mut ParseContext) -> Result<(), ParseError>,
    ) -> Result<(), ParseError> {
        let Some(start) = &self.state.current_start else {
            panic!("parse_attributes() must be called immediately after encountering a start tag.");
        };
        let mut property_buf = Vec::new();
        property_buf.push(b'[');
        self.state.buf1.clear();
        self.state.buf1.push(b'@');
        for (index, attr) in start.attributes().flatten().enumerate() {
            if index > 0 {
                property_buf.push(b',');
            }
            let (nsres, localname) = self.reader.resolver().resolve_attribute(attr.key);
            self.state.buf1.extend(wellknown_prefix_from_nsres(&nsres));
            self.state.buf1.extend(localname.as_ref().as_bytes());
            property_buf.extend(wellknown_prefix_from_nsres(&nsres));
            property_buf.extend(localname.as_ref().as_bytes());
            property_buf.extend(b"=");
            property_buf.extend(attr.value.as_ref().as_bytes());

            logic(
                self.state.buf1.as_ref(),       // attribute path "@nsprefix:name"
                attr.value.as_ref().as_bytes(), // attribute value
                &mut self.state.context,
            )?;
            self.state.buf1.truncate(1);
        }
        property_buf.push(b']');
        self.state.path_buf.extend(&property_buf);
        Ok(())
    }

    pub fn find_codespace_attr(&mut self) -> Option<String> {
        let Some(start) = &self.state.current_start else {
            panic!("find_codespace() must be called immediately after encountering a start tag.");
        };
        for attr in start.attributes().flatten() {
            if attr.key.as_ref().as_bytes() == b"codeSpace" {
                return Some(String::from_utf8_lossy(attr.value.as_ref().as_bytes()).into_owned());
            }
        }
        None
    }

    pub fn skip_current_element(&mut self) -> Result<(), ParseError> {
        let Some(start) = &self.state.current_start else {
            panic!(
                "skip_current_element() must be called immediately after encountering a new \
                 starting tag."
            );
        };
        self.reader
            .read_to_end_into(start.name(), &mut self.state.buf1)?;
        self.state
            .path_buf
            .truncate(self.state.path_stack_indices.pop().unwrap());
        self.state.current_start = None;
        Ok(())
    }

    /// Gets the current sub-tree path to the current element.
    pub fn current_path(&self) -> Vec<u8> {
        if self.path_start + 1 < self.state.path_buf.len() {
            let current_path = &self.state.path_buf[self.path_start + 1..];
            let path = String::from_utf8_lossy(current_path);
            if let Some(captures) = PROPERTY_PATTERN.captures(path.to_string().as_str()) {
                if let Some(value) = captures.get(1).map(|m| m.as_str()) {
                    let result = value.to_string();
                    result.into_bytes()
                } else {
                    current_path.to_vec()
                }
            } else {
                current_path.to_vec()
            }
        } else {
            Vec::new()
        }
    }

    /// Gets the current absolute path from the root to the current element.
    pub fn current_absolute_path(&self) -> &[u8] {
        &self.state.path_buf
    }

    /// Expect a XML text content and return it.
    pub fn parse_text(&mut self) -> Result<&str, ParseError> {
        self.state.buf2.clear();
        self.state.current_start = None;
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    return Err(ParseError::SchemaViolation(format!(
                        "Text content is expected, but a <{}> is found.",
                        start.local_name().as_ref()
                    )));
                }
                Ok(Some(Event::Text(text))) => self.state.buf2.extend(text.as_bytes()),
                Ok(Some(Event::End(_))) => {
                    self.state
                        .path_buf
                        .truncate(self.state.path_stack_indices.pop().unwrap());
                    return str::from_utf8(self.state.buf2.as_ref())
                        .map_err(|e| ParseError::InvalidValue(format!("Invalid UTF-8: {e}")));
                }
                Err(e) => return Err(e.into()),
                _ => (),
            }
        }
    }

    pub fn context(&self) -> &ParseContext<'_> {
        &self.state.context
    }

    pub fn context_mut(&mut self) -> &mut ParseContext<'b> {
        &mut self.state.context
    }

    pub fn id_to_integer_id(&mut self, id: String) -> LocalId {
        LocalId::from(id)
    }

    pub fn collect_feature_hrefs(&mut self) -> Vec<(Url, String)> {
        std::mem::take(&mut self.state.pending_feature_hrefs)
    }

    /// Records the state at the start of the current property element, so that
    /// the property can be skipped if it fails to parse. Returns `None` unless the
    /// context is lenient.
    #[doc(hidden)]
    pub fn recovery_point(&self) -> Option<RecoveryPoint> {
        if !self.state.context.lenient {
            return None;
        }
        let start = self.state.current_start.as_ref()?;
        Some(RecoveryPoint {
            depth: self.state.path_stack_indices.len(),
            name: start.name().as_ref().to_owned(),
            path: self.state.path_buf.clone(),
            geometry: self.state.geometry_collector.snapshot(),
            feature_hrefs: self.state.pending_feature_hrefs.len(),
        })
    }

    /// Passes `result` through, unless it is a recoverable error and `point` is set
    /// (lenient mode). Then it skips the rest of the property element, restores the
    /// state recorded in `point`, logs a warning and returns `Ok(())`.
    #[doc(hidden)]
    pub fn recover(
        &mut self,
        point: Option<RecoveryPoint>,
        result: Result<(), ParseError>,
    ) -> Result<(), ParseError> {
        let (Err(err), Some(point)) = (&result, point) else {
            return result;
        };
        if !err.is_recoverable() {
            return result;
        }

        // The property element is still open unless the error was raised after its end tag
        if self.state.path_stack_indices.len() >= point.depth {
            // Elements with the same name as the property may still be open inside it
            // (e.g. nested gen:genericAttributeSet). Each of them needs its own end tag.
            let path_buf = &self.state.path_buf;
            let starts = &self.state.path_stack_indices[point.depth - 1..];
            let ends = starts.iter().skip(1).copied().chain([path_buf.len()]);
            // "/{ns_prefix}:{localname}", optionally followed by "[{attributes}]"
            let name_of =
                |start: usize, end: usize| path_buf[start + 1..end].split(|&c| c == b'[').next();
            let property_name = name_of(starts[0], ends.clone().next().unwrap());
            let open = starts
                .iter()
                .zip(ends)
                .filter(|&(&start, end)| name_of(start, end) == property_name)
                .count();
            for _ in 0..open {
                self.reader
                    .read_to_end_into(QName(&point.name), &mut self.state.buf1)?;
            }
            self.state
                .path_buf
                .truncate(self.state.path_stack_indices[point.depth - 1]);
            self.state.path_stack_indices.truncate(point.depth - 1);
        }
        self.state
            .feature_stack
            .retain(|(_, _, depth)| *depth < point.depth);
        self.state.current_start = None;
        self.state.geometry_collector.rollback(&point.geometry);
        self.state
            .pending_feature_hrefs
            .truncate(point.feature_hrefs);

        log::warn!(
            "Skipped {} (feature {:?}): {err}",
            String::from_utf8_lossy(&point.path),
            self.state
                .feature_stack
                .last()
                .map(|(id, _, _)| id.as_str()),
        );
        Ok(())
    }

    pub fn collect_geometries(&mut self, envelope_crs_uri: Option<String>) -> GeometryStore {
        let collector = std::mem::take(&mut self.state.geometry_collector);
        collector.into_geometries(envelope_crs_uri)
    }

    /// Extract feature ID and feature type from the current parsing context.
    ///
    /// # Important
    /// The returned `feature_type` is **guaranteed to be a CityGML Feature Type** defined in the
    /// CityGML specification (e.g., `bldg:Building`, `bldg:GroundSurface`, `tran:Road`).
    ///
    /// This function is only called from `parse_geometric_attr()`, which itself is only invoked
    /// for fields marked with `#[citygml(geom = ...)]` attribute in structs decorated with
    /// `#[citygml_feature]` macro. These macros are used exclusively for CityGML Feature Types
    /// defined in the specification.
    ///
    /// **Therefore, arbitrary XML tag names will never be returned as feature_type.**
    ///
    /// # Returns
    /// * `(Some(id), Some(type))` - feature_id from parent with gml:id, feature_type from current element
    /// * `(None, Some(type))` - No parent with gml:id, feature_type from current element
    /// * `(None, None)` - When extraction fails
    ///
    /// # Behavior
    /// - `feature_id`: Extracted from the nearest parent element with gml:id attribute (from feature_stack)
    /// - `feature_type`: Extracted from the current element's tag name (the element containing the geometry)
    ///
    /// This ensures that for structures like `Building[gml:id=X] → boundedBy → GroundSurface → geometry`:
    /// - `feature_id` = "X" (from Building)
    /// - `feature_type` = "bldg:GroundSurface" (from the current element with geometry)
    pub fn extract_feature_id_and_type(&self) -> (Option<String>, Option<String>) {
        // Extract feature_id from the feature stack (nearest parent with gml:id)
        let feature_id = self.state.feature_stack.last().map(|(id, _, _)| id.clone());

        // Extract feature_type from current element's path
        if self.state.path_stack_indices.len() < 2 {
            return (feature_id, None);
        }

        let paths = String::from_utf8_lossy(self.state.path_buf.as_ref());
        let start = self.state.path_stack_indices[self.state.path_stack_indices.len() - 2];
        let end = self.state.path_stack_indices[self.state.path_stack_indices.len() - 1];
        let before_tag = &paths[start + 1..end];

        // Extract feature_type from the current element's tag
        let feature_type = if !before_tag.is_empty() {
            if !before_tag.contains('[') {
                // No brackets at all - simple tag name
                Some(before_tag.to_string())
            } else {
                // Has brackets - extract tag name before the bracket
                before_tag.split('[').next().map(|tag| tag.to_string())
            }
        } else {
            None
        };

        (feature_id, feature_type)
    }

    /// Extract the CityGML property name from the current path
    /// Returns the PropertyType enum
    fn extract_property_name(&self) -> Option<PropertyType> {
        if self.state.path_stack_indices.is_empty() {
            return None;
        }

        let paths = String::from_utf8_lossy(self.state.path_buf.as_ref());
        let start = self.state.path_stack_indices[self.state.path_stack_indices.len() - 1];
        let path_segment = &paths[start + 1..];

        // Extract just the local name without namespace prefix
        // e.g., "bldg:lod2MultiSurface" -> "lod2MultiSurface"
        // Using maybe_from_str as not all gml objects have geometric properties
        path_segment
            .split('/')
            .next()
            .and_then(|s| s.split(':').next_back())
            .and_then(PropertyType::maybe_from_str)
    }

    /// Expect a geometric attribute of CityGML
    #[inline(never)]
    pub fn parse_geometric_attr(
        &mut self,
        geomref: &mut GeometryRefs,
        lod: u8,
        geomtype: GeometryParseType,
    ) -> Result<(), ParseError> {
        // On failure, drop the refs added so far, as their geometries are rolled back
        // in lenient mode
        let len = geomref.len();
        let result = self.parse_geometric_attr_inner(geomref, lod, geomtype);
        if result.is_err() {
            geomref.truncate(len);
        }
        result
    }

    fn parse_geometric_attr_inner(
        &mut self,
        geomref: &mut GeometryRefs,
        lod: u8,
        geomtype: GeometryParseType,
    ) -> Result<(), ParseError> {
        use GeometryParseType::*;
        let (feature_id, feature_type) = self.extract_feature_id_and_type();
        let property_name = self.extract_property_name();
        match geomtype {
            Solid => {
                self.parse_solid_prop(geomref, lod, feature_id, feature_type, property_name)?
            }
            MultiSolid => {
                self.parse_multi_solid_prop(geomref, lod, feature_id, feature_type, property_name)?
            }
            MultiSurface => self.parse_multi_surface_prop(
                geomref,
                lod,
                feature_id,
                feature_type,
                property_name,
            )?,
            Surface => {
                self.parse_surface_prop(geomref, lod, feature_id, feature_type, property_name)?
            } // FIXME
            Geometry => {
                self.parse_geometry_prop(geomref, lod, feature_id, feature_type, property_name)?
            } // FIXME: not only surfaces
            Triangulated => {
                self.parse_triangulated_prop(geomref, lod, feature_id, feature_type, property_name)?
            } // FIXME
            Point => todo!(),      // FIXME
            MultiPoint => todo!(), // FIXME
            MultiCurve => {
                self.parse_curve_prop(geomref, lod, feature_id, feature_type, property_name, false)?
            }
            CompositeCurve => {
                self.parse_curve_prop(geomref, lod, feature_id, feature_type, property_name, true)?
            }
        }

        self.state
            .path_buf
            .truncate(self.state.path_stack_indices.pop().unwrap());

        Ok(())
    }

    fn parse_curve_prop(
        &mut self,
        geomrefs: &mut GeometryRefs,
        lod: u8,
        feature_id: Option<String>,
        feature_type: Option<String>,
        property_name: Option<PropertyType>,
        composite: bool,
    ) -> Result<(), ParseError> {
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let curve_id = extract_gmlid(&start, self.reader);
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    let line_begin = self.state.geometry_collector.multilinestring.len();

                    let gml_geometry_type = GmlGeometryType::maybe_from_str(
                        &String::from_utf8_lossy(localname.as_ref().as_bytes()),
                    );
                    match (nsres, localname.as_ref().as_bytes(), composite) {
                        (Bound(GML31_NS), b"MultiCurve", false) => self.parse_multi_curve()?,
                        (Bound(GML31_NS), b"CompositeCurve", true) => {
                            self.parse_composite_curve()?
                        }
                        // Network properties are typed gml:GeometricComplexPropertyType
                        // (e.g. a railway's lod0Network holds one centerline per track)
                        (Bound(GML31_NS), b"GeometricComplex", true) => {
                            self.parse_geometric_complex()?
                        }
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Expected {} but found <{}>",
                                if composite {
                                    "CompositeCurve"
                                } else {
                                    "MultiCurve"
                                },
                                String::from_utf8_lossy(start.name().as_ref().as_bytes())
                            )))
                        }
                    }

                    let line_end = self.state.geometry_collector.multilinestring.len();
                    if line_end - line_begin > 0 {
                        geomrefs.push(GeometryRef {
                            ty: GeometryType::Curve,
                            property_name,
                            gml_geometry_type,
                            lod,
                            pos: line_begin as u32,
                            len: (line_end - line_begin) as u32,
                            id: curve_id,
                            feature_id: feature_id.clone(),
                            feature_type: feature_type.clone(),
                            unresolved_refs: vec![],
                            resolved_ranges: vec![],
                        });
                    }
                }
                Ok(Some(Event::End(_))) => break,
                Ok(Some(Event::Text(_))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content".into(),
                    ))
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn parse_multi_curve(&mut self) -> Result<(), ParseError> {
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"curveMember") => {
                            self.parse_curve_member(&mut CurveSink::LineStrings)?;
                        }
                        (Bound(GML31_NS), b"curveMembers") => {
                            self.parse_curve_members(&mut CurveSink::LineStrings)?;
                        }
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Expected curveMember or curveMembers but found <{}>",
                                String::from_utf8_lossy(localname.as_ref().as_bytes())
                            )))
                        }
                    }
                }
                Ok(Some(Event::End(end))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(end.name());
                    if nsres == Bound(GML31_NS) && localname.as_ref().as_bytes() == b"MultiCurve" {
                        return Ok(());
                    }
                }
                Ok(Some(Event::Text(_))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content".into(),
                    ))
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Parse a gml:GeometricComplex whose elements are curves
    fn parse_geometric_complex(&mut self) -> Result<(), ParseError> {
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"element") => self.parse_geometric_complex_element()?,
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Expected element but found <{}>",
                                String::from_utf8_lossy(localname.as_ref().as_bytes())
                            )))
                        }
                    }
                }
                Ok(Some(Event::End(end))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(end.name());
                    if nsres == Bound(GML31_NS)
                        && localname.as_ref().as_bytes() == b"GeometricComplex"
                    {
                        return Ok(());
                    }
                }
                Ok(Some(Event::Text(_))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content".into(),
                    ))
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Parse a gml:element of a gml:GeometricComplex. Only curve primitives are accepted.
    fn parse_geometric_complex_element(&mut self) -> Result<(), ParseError> {
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"CompositeCurve") => self.parse_composite_curve()?,
                        (Bound(GML31_NS), b"LineString") => {
                            self.parse_linestring(&mut CurveSink::LineStrings)?
                        }
                        (Bound(GML31_NS), b"Curve") => {
                            self.parse_curve(&mut CurveSink::LineStrings)?
                        }
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Expected CompositeCurve, LineString or Curve but found <{}>",
                                String::from_utf8_lossy(localname.as_ref().as_bytes())
                            )))
                        }
                    }
                }
                Ok(Some(Event::End(_))) => return Ok(()),
                Ok(Some(Event::Text(_))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content".into(),
                    ))
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn parse_composite_curve(&mut self) -> Result<(), ParseError> {
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"curveMember") => {
                            self.parse_curve_member(&mut CurveSink::LineStrings)?;
                        }
                        (Bound(GML31_NS), b"curveMembers") => {
                            self.parse_curve_members(&mut CurveSink::LineStrings)?;
                        }
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Expected curveMember or curveMembers but found <{}>",
                                String::from_utf8_lossy(localname.as_ref().as_bytes())
                            )))
                        }
                    }
                }
                Ok(Some(Event::End(end))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(end.name());
                    if nsres == Bound(GML31_NS)
                        && localname.as_ref().as_bytes() == b"CompositeCurve"
                    {
                        return Ok(());
                    }
                }
                Ok(Some(Event::Text(_))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content".into(),
                    ))
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn parse_multi_surface_prop(
        &mut self,
        geomrefs: &mut GeometryRefs,
        lod: u8,
        feature_id: Option<String>,
        feature_type: Option<String>,
        property_name: Option<PropertyType>,
    ) -> Result<(), ParseError> {
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let surface_id = extract_gmlid(&start, self.reader);
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    let poly_begin = self.state.geometry_collector.multipolygon.len();

                    let gml_geometry_type = GmlGeometryType::maybe_from_str(
                        &String::from_utf8_lossy(localname.as_ref().as_bytes()),
                    );
                    let geomtype = match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"MultiSurface") => {
                            self.parse_multi_surface()?;
                            GeometryType::Surface
                        }
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Expected MultiSurface but found <{}>",
                                String::from_utf8_lossy(start.name().as_ref().as_bytes())
                            )))
                        }
                    };

                    let poly_end = self.state.geometry_collector.multipolygon.len();
                    let hrefs = std::mem::take(&mut self.state.geometry_collector.pending_hrefs);
                    if poly_end - poly_begin > 0 || !hrefs.is_empty() {
                        geomrefs.push(GeometryRef {
                            ty: geomtype,
                            property_name,
                            gml_geometry_type,
                            lod,
                            pos: poly_begin as u32,
                            len: (poly_end - poly_begin) as u32,
                            id: surface_id.clone(),
                            feature_id: feature_id.clone(),
                            feature_type: feature_type.clone(),
                            unresolved_refs: hrefs,
                            resolved_ranges: vec![],
                        });

                        // record a partial surface span
                        if let Some(id) = surface_id {
                            self.state
                                .geometry_collector
                                .surface_spans
                                .push(SurfaceSpan {
                                    id,
                                    start: poly_begin as u32,
                                    end: poly_end as u32,
                                });
                        }
                    }
                }
                Ok(Some(Event::End(_))) => break,
                Ok(Some(Event::Text(_))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content".into(),
                    ))
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn parse_surface_prop(
        &mut self,
        geomrefs: &mut GeometryRefs,
        lod: u8,
        feature_id: Option<String>,
        feature_type: Option<String>,
        property_name: Option<PropertyType>,
    ) -> Result<(), ParseError> {
        // gml:SurfacePropertyType: the surface is the direct child of the property
        // (no gml:surfaceMember wrapper), so stop at the property's own end tag.
        let poly_begin = self.state.geometry_collector.multipolygon.len();
        let mut surface_id = None;
        let mut seen_surface = false;
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    if seen_surface {
                        return Err(ParseError::SchemaViolation(
                            "Only one surface is expected in a surface property".into(),
                        ));
                    }
                    seen_surface = true;
                    surface_id = extract_gmlid(&start, self.reader);
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"Polygon") => self.parse_polygon()?,
                        (Bound(GML31_NS), b"CompositeSurface") => {
                            self.parse_composite_surface()?;
                        }
                        (Bound(GML31_NS), b"OrientableSurface") => {
                            let flip = is_negative_orientation(&start);
                            self.parse_orientable_surface(flip)?;
                            // parse_orientable_surface() stops at </gml:baseSurface>
                            expect_end(self.reader, &mut self.state.buf1)?;
                        }
                        (Bound(GML31_NS), b"Surface") => {
                            self.parse_surface()?;
                            // parse_surface() stops at </gml:patches>
                            expect_end(self.reader, &mut self.state.buf1)?;
                        }
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Unexpected element <{}> by parsing surface property",
                                String::from_utf8_lossy(localname.as_ref().as_bytes())
                            )))
                        }
                    }
                }
                Ok(Some(Event::End(_))) => break,
                Ok(Some(Event::Text(_))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content".into(),
                    ))
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }

        let poly_end = self.state.geometry_collector.multipolygon.len();
        let hrefs = std::mem::take(&mut self.state.geometry_collector.pending_hrefs);
        if poly_end - poly_begin > 0 || !hrefs.is_empty() {
            geomrefs.push(GeometryRef {
                ty: GeometryType::Surface,
                property_name,
                gml_geometry_type: Some(GmlGeometryType::Surface),
                lod,
                pos: poly_begin as u32,
                len: (poly_end - poly_begin) as u32,
                id: surface_id.clone(),
                feature_id,
                feature_type,
                unresolved_refs: hrefs,
                resolved_ranges: vec![],
            });
        }
        // record a partial surface span
        if let Some(id) = surface_id {
            if poly_end > poly_begin {
                self.state
                    .geometry_collector
                    .surface_spans
                    .push(SurfaceSpan {
                        id,
                        start: poly_begin as u32,
                        end: poly_end as u32,
                    });
            }
        }
        Ok(())
    }

    fn parse_solid_prop(
        &mut self,
        geomrefs: &mut GeometryRefs,
        lod: u8,
        feature_id: Option<String>,
        feature_type: Option<String>,
        property_name: Option<PropertyType>,
    ) -> Result<(), ParseError> {
        let poly_begin = self.state.geometry_collector.multipolygon.len();

        if expect_start(self.reader, &mut self.state.buf1, GML31_NS, b"Solid")? {
            self.parse_solid()?;
            expect_end(self.reader, &mut self.state.buf1)?;
        }

        let poly_end = self.state.geometry_collector.multipolygon.len();
        let hrefs = std::mem::take(&mut self.state.geometry_collector.pending_hrefs);
        if poly_end - poly_begin > 0 || !hrefs.is_empty() {
            geomrefs.push(GeometryRef {
                ty: GeometryType::Solid,
                property_name,
                gml_geometry_type: Some(GmlGeometryType::Solid),
                lod,
                pos: poly_begin as u32,
                len: (poly_end - poly_begin) as u32,
                id: None,
                feature_id,
                feature_type,
                unresolved_refs: hrefs,
                resolved_ranges: vec![],
            });
        }
        Ok(())
    }

    fn parse_multi_solid_prop(
        &mut self,
        geomrefs: &mut GeometryRefs,
        lod: u8,
        feature_id: Option<String>,
        feature_type: Option<String>,
        property_name: Option<PropertyType>,
    ) -> Result<(), ParseError> {
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    let poly_begin = self.state.geometry_collector.multipolygon.len();

                    let gml_geometry_type = GmlGeometryType::maybe_from_str(
                        &String::from_utf8_lossy(localname.as_ref().as_bytes()),
                    );
                    let geomtype = match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"MultiSolid") => {
                            self.parse_multi_solid()?;
                            GeometryType::Solid
                        }
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Expected MultiSolid but found <{}>",
                                String::from_utf8_lossy(start.name().as_ref().as_bytes())
                            )))
                        }
                    };

                    let poly_end = self.state.geometry_collector.multipolygon.len();
                    if poly_end - poly_begin > 0 {
                        geomrefs.push(GeometryRef {
                            ty: geomtype,
                            property_name,
                            gml_geometry_type,
                            lod,
                            pos: poly_begin as u32,
                            len: (poly_end - poly_begin) as u32,
                            id: None,
                            feature_id: feature_id.clone(),
                            feature_type: feature_type.clone(),
                            unresolved_refs: vec![],
                            resolved_ranges: vec![],
                        });
                    }
                }
                Ok(Some(Event::End(_))) => break,
                Ok(Some(Event::Text(_))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content".into(),
                    ))
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn parse_multi_geometry(
        &mut self,
        geomrefs: &mut GeometryRefs,
        lod: u8,
        feature_id: Option<String>,
        feature_type: Option<String>,
        property_name: Option<PropertyType>,
    ) -> Result<(), ParseError> {
        let mut inside_member = false;
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());

                    match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"geometryMember") => {
                            inside_member = true;
                            self.parse_geometry_prop(
                                geomrefs,
                                lod,
                                feature_id.clone(),
                                feature_type.clone(),
                                property_name,
                            )?;
                        }
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Unexpected geometry elements <{}>",
                                String::from_utf8_lossy(start.name().as_ref().as_bytes())
                            )))
                        }
                    };
                }
                Ok(Some(Event::End(_))) => {
                    if inside_member {
                        inside_member = false;
                    } else {
                        break;
                    }
                }
                Ok(Some(Event::Text(_))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content".into(),
                    ))
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn parse_geometry_prop(
        &mut self,
        geomrefs: &mut GeometryRefs,
        lod: u8,
        feature_id: Option<String>,
        feature_type: Option<String>,
        property_name: Option<PropertyType>,
    ) -> Result<(), ParseError> {
        let mut surface_id = None;
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    let poly_begin = self.state.geometry_collector.multipolygon.len();
                    let line_begin = self.state.geometry_collector.multilinestring.len();
                    let point_begin = self.state.geometry_collector.multipoint.len();
                    let mut poly_end: Option<usize> = None;
                    let mut line_end: Option<usize> = None;
                    let mut point_end: Option<usize> = None;

                    for attr in start.attributes().flatten() {
                        let (nsres, localname) = self.reader.resolver().resolve_attribute(attr.key);
                        // surface id
                        if nsres == Bound(GML31_NS) && localname.as_ref().as_bytes() == b"id" {
                            let id =
                                String::from_utf8_lossy(attr.value.as_ref().as_bytes()).to_string();
                            surface_id = Some(LocalId::from(id));
                        }
                        if localname.as_ref().as_bytes() == b"srsName" {
                            self.state.geometry_collector.geometry_crs_uri = Some(
                                String::from_utf8_lossy(attr.value.as_ref().as_bytes()).to_string(),
                            );
                        }
                    }
                    let gml_geometry_type = GmlGeometryType::maybe_from_str(
                        &String::from_utf8_lossy(localname.as_ref().as_bytes()),
                    );
                    let geomtype = match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"MultiGeometry") => {
                            self.parse_multi_geometry(
                                geomrefs,
                                lod,
                                feature_id.clone(),
                                feature_type.clone(),
                                property_name,
                            )?;
                            return Ok(());
                        }
                        (Bound(GML31_NS), b"Solid") => {
                            self.parse_solid()?;
                            poly_end = Some(self.state.geometry_collector.multipolygon.len());
                            GeometryType::Solid
                        }
                        (Bound(GML31_NS), b"MultiSurface") => {
                            self.parse_multi_surface()?;
                            poly_end = Some(self.state.geometry_collector.multipolygon.len());
                            GeometryType::Surface
                        }
                        (Bound(GML31_NS), b"CompositeSurface") => {
                            self.parse_composite_surface()?;
                            poly_end = Some(self.state.geometry_collector.multipolygon.len());
                            GeometryType::Surface
                        }
                        (Bound(GML31_NS), b"OrientableSurface") => {
                            let flip = is_negative_orientation(&start);
                            let base_surface_id = self.parse_orientable_surface(flip)?;
                            if let Some(base_surface_id) = base_surface_id {
                                surface_id = Some(base_surface_id);
                            }
                            poly_end = Some(self.state.geometry_collector.multipolygon.len());
                            GeometryType::Surface
                        }
                        (Bound(GML31_NS), b"Polygon") => {
                            self.parse_polygon()?;
                            poly_end = Some(self.state.geometry_collector.multipolygon.len());
                            GeometryType::Surface
                        }
                        (Bound(GML31_NS), b"LineString") => {
                            self.parse_linestring(&mut CurveSink::LineStrings)?;
                            line_end = Some(self.state.geometry_collector.multilinestring.len());
                            GeometryType::Curve
                        }
                        (Bound(GML31_NS), b"MultiCurve") => {
                            self.parse_multi_curve()?;
                            line_end = Some(self.state.geometry_collector.multilinestring.len());
                            GeometryType::Curve
                        }
                        (Bound(GML31_NS), b"CompositeCurve") => {
                            self.parse_composite_curve()?;
                            line_end = Some(self.state.geometry_collector.multilinestring.len());
                            GeometryType::Curve
                        }
                        (Bound(GML31_NS), b"TriangulatedSurface" | b"Tin") => {
                            self.parse_triangulated_surface()?;
                            poly_end = Some(self.state.geometry_collector.multipolygon.len());
                            GeometryType::Triangle
                        }
                        (Bound(GML31_NS), b"Point") => {
                            self.parse_point()?;
                            point_end = Some(self.state.geometry_collector.multipoint.len());
                            GeometryType::Point
                        }
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Unexpected geometry elements <{}>",
                                String::from_utf8_lossy(start.name().as_ref().as_bytes())
                            )))
                        }
                    };
                    let hrefs = std::mem::take(&mut self.state.geometry_collector.pending_hrefs);
                    if let Some(poly_end) = poly_end {
                        if poly_end - poly_begin > 0 || !hrefs.is_empty() {
                            geomrefs.push(GeometryRef {
                                ty: geomtype,
                                property_name,
                                gml_geometry_type,
                                lod,
                                pos: poly_begin as u32,
                                len: (poly_end - poly_begin) as u32,
                                id: surface_id.clone(),
                                feature_id: feature_id.clone(),
                                feature_type: feature_type.clone(),
                                unresolved_refs: hrefs,
                                resolved_ranges: vec![],
                            });
                        }
                        // record a partial surface span
                        if let Some(id) = surface_id.clone() {
                            self.state
                                .geometry_collector
                                .surface_spans
                                .push(SurfaceSpan {
                                    id,
                                    start: poly_begin as u32,
                                    end: poly_end as u32,
                                });
                        }
                    }
                    if let Some(line_end) = line_end {
                        if line_end - line_begin > 0 {
                            geomrefs.push(GeometryRef {
                                ty: geomtype,
                                property_name,
                                gml_geometry_type,
                                lod,
                                pos: line_begin as u32,
                                len: (line_end - line_begin) as u32,
                                id: surface_id.clone(),
                                feature_id: feature_id.clone(),
                                feature_type: feature_type.clone(),
                                unresolved_refs: vec![],
                                resolved_ranges: vec![],
                            });
                        }
                    }
                    if let Some(point_end) = point_end {
                        if point_end - point_begin > 0 {
                            geomrefs.push(GeometryRef {
                                ty: geomtype,
                                property_name,
                                gml_geometry_type,
                                lod,
                                pos: point_begin as u32,
                                len: (point_end - point_begin) as u32,
                                id: surface_id.clone(),
                                feature_id: feature_id.clone(),
                                feature_type: feature_type.clone(),
                                unresolved_refs: vec![],
                                resolved_ranges: vec![],
                            });
                        }
                    }
                }
                Ok(Some(Event::End(_))) => break,
                Ok(Some(Event::Text(_))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content".into(),
                    ))
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn parse_triangulated_prop(
        &mut self,
        geomrefs: &mut GeometryRefs,
        lod: u8,
        feature_id: Option<String>,
        feature_type: Option<String>,
        property_name: Option<PropertyType>,
    ) -> Result<(), ParseError> {
        let poly_begin = self.state.geometry_collector.multipolygon.len();
        let mut gml_geometry_type = None;

        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    gml_geometry_type = GmlGeometryType::maybe_from_str(&String::from_utf8_lossy(
                        localname.as_ref().as_bytes(),
                    ));
                    match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"TriangulatedSurface") => {
                            self.parse_triangulated_surface()?
                        }
                        (Bound(GML31_NS), b"Tin") => self.parse_triangulated_surface()?,
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Unexpected element <{}> by parse triangulated prop",
                                String::from_utf8_lossy(localname.as_ref().as_bytes())
                            )))
                        }
                    }
                }
                Ok(Some(Event::End(_))) => break,
                Ok(Some(Event::Text(_))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content".into(),
                    ))
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }

        let poly_end = self.state.geometry_collector.multipolygon.len();
        if poly_end - poly_begin > 0 {
            geomrefs.push(GeometryRef {
                ty: GeometryType::Triangle,
                property_name,
                gml_geometry_type,
                lod,
                pos: poly_begin as u32,
                len: (poly_end - poly_begin) as u32,
                id: None,
                feature_id,
                feature_type,
                unresolved_refs: vec![],
                resolved_ranges: vec![],
            });
        }
        Ok(())
    }

    fn parse_curve_member(&mut self, sink: &mut CurveSink) -> Result<(), ParseError> {
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"LineString") => {
                            self.parse_linestring(sink)?;
                        }
                        (Bound(GML31_NS), b"Curve") => {
                            self.parse_curve(sink)?;
                        }
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Expected <LineString> or <Curve>, but found {}",
                                String::from_utf8_lossy(localname.as_ref().as_bytes())
                            )))
                        }
                    };
                }
                Ok(Some(Event::End(_))) => return Ok(()),
                Ok(Some(Event::Text(text))) => {
                    return Err(ParseError::SchemaViolation(format!(
                        "Unexpected text content: {:?}",
                        text
                    )))
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn parse_curve_members(&mut self, sink: &mut CurveSink) -> Result<(), ParseError> {
        // curveMembers is an array property that contains multiple curve elements directly
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"LineString") => {
                            self.parse_linestring(sink)?;
                        }
                        (Bound(GML31_NS), b"Curve") => {
                            self.parse_curve(sink)?;
                        }
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Expected <LineString> or <Curve> in curveMembers, but found {}",
                                String::from_utf8_lossy(localname.as_ref().as_bytes())
                            )))
                        }
                    };
                }
                Ok(Some(Event::End(_))) => return Ok(()),
                Ok(Some(Event::Text(_))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content".into(),
                    ))
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn parse_curve(&mut self, sink: &mut CurveSink) -> Result<(), ParseError> {
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"segments") => {
                            self.parse_curve_segments(sink)?;
                        }
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Expected <segments> in Curve, but found {}",
                                String::from_utf8_lossy(localname.as_ref().as_bytes())
                            )))
                        }
                    };
                }
                Ok(Some(Event::End(_))) => return Ok(()),
                Ok(Some(Event::Text(_))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content in Curve".into(),
                    ))
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn parse_curve_segments(&mut self, sink: &mut CurveSink) -> Result<(), ParseError> {
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"LineStringSegment") => {
                            // LineStringSegment has same structure as LineString (posList)
                            self.parse_linestring(sink)?;
                        }
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Expected <LineStringSegment> in segments, but found {}",
                                String::from_utf8_lossy(localname.as_ref().as_bytes())
                            )))
                        }
                    };
                }
                Ok(Some(Event::End(_))) => return Ok(()),
                Ok(Some(Event::Text(_))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content in segments".into(),
                    ))
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn parse_solid(&mut self) -> Result<(), ParseError> {
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"exterior") => {
                            // Continue reading
                        }
                        (Bound(GML31_NS), b"interior") => {
                            return Err(ParseError::SchemaViolation(
                                "interior elements in Solid are not yet supported".into(),
                            ));
                        }
                        (Bound(GML31_NS), b"CompositeSurface") => {
                            self.parse_composite_surface()?;
                        }
                        (Bound(GML31_NS), b"TriangulatedSurface" | b"Tin") => {
                            self.parse_triangulated_surface()?;
                        }
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Unexpected/unimplemented element <{}> in Solid",
                                String::from_utf8_lossy(localname.as_ref().as_bytes())
                            )));
                        }
                    }
                }
                Ok(Some(Event::End(end))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(end.name());
                    if nsres == Bound(GML31_NS) && localname.as_ref().as_bytes() == b"Solid" {
                        return Ok(());
                    }
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Parses gml:TriangulatedSurface or gml:Tin.
    ///
    /// gml:Tin has stopLines, breakLines, maxLength and controlPoint after
    /// trianglePatches. They are not needed for the triangle geometry, so they are skipped.
    fn parse_triangulated_surface(&mut self) -> Result<(), ParseError> {
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"trianglePatches") => {
                            self.parse_triangle_patch_array()?
                        }
                        (
                            Bound(GML31_NS),
                            b"stopLines" | b"breakLines" | b"maxLength" | b"controlPoint",
                        ) => {
                            let name = start.name().as_ref().to_owned();
                            self.reader
                                .read_to_end_into(QName(&name), &mut self.state.buf1)?;
                        }
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Unexpected element <{}> in TriangulatedSurface/Tin",
                                String::from_utf8_lossy(localname.as_ref().as_bytes())
                            )))
                        }
                    }
                }
                Ok(Some(Event::End(_))) => return Ok(()),
                Ok(Some(Event::Text(_))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content".into(),
                    ))
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn parse_triangle_patch_array(&mut self) -> Result<(), ParseError> {
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"Triangle") => self.parse_polygon()?,
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Unexpected element <{}> by parsing triangle patch array",
                                String::from_utf8_lossy(localname.as_ref().as_bytes())
                            )))
                        }
                    }
                }
                Ok(Some(Event::End(_))) => return Ok(()),
                Ok(Some(Event::Text(_))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content".into(),
                    ))
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn parse_multi_surface(&mut self) -> Result<(), ParseError> {
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"surfaceMember") => {
                            if let Some((file_url, id)) = extract_xlink_href(
                                &start,
                                self.reader,
                                self.state.context.source_url(),
                            ) {
                                self.state.geometry_collector.pending_hrefs.push((
                                    file_url,
                                    LocalId::from(id),
                                    false,
                                ));
                            } else {
                                self.parse_surface_member()?;
                            }
                        }
                        (_, localname) => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Unexpected element <{}> by parsing multi surface",
                                String::from_utf8_lossy(localname)
                            )))
                        }
                    };
                }
                Ok(Some(Event::End(end))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(end.name());
                    if nsres == Bound(GML31_NS) && localname.as_ref().as_bytes() == b"MultiSurface"
                    {
                        return Ok(());
                    }
                }
                Ok(Some(Event::Text(_))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content".into(),
                    ))
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn parse_multi_solid(&mut self) -> Result<(), ParseError> {
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"solidMember") => {
                            // To handle solid IDs, implement a parse_solid_member() and call extract_gmlid() there.
                            // Currently we just handle solid member parsing here.
                        }
                        (Bound(GML31_NS), b"Solid") => {
                            self.parse_solid()?;
                        }
                        (_, localname) => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Unexpected element <{}> by parsing multi solid",
                                String::from_utf8_lossy(localname)
                            )))
                        }
                    };
                }
                Ok(Some(Event::End(end))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(end.name());
                    if nsres == Bound(GML31_NS) && localname.as_ref().as_bytes() == b"MultiSolid" {
                        return Ok(());
                    }
                }
                Ok(Some(Event::Text(_))) => {
                    // Ignore whitespace
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn parse_composite_surface(&mut self) -> Result<(), ParseError> {
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"surfaceMember") => {
                            if let Some((file_url, id)) = extract_xlink_href(
                                &start,
                                self.reader,
                                self.state.context.source_url(),
                            ) {
                                self.state.geometry_collector.pending_hrefs.push((
                                    file_url,
                                    LocalId::from(id),
                                    false,
                                ));
                            } else {
                                self.parse_surface_member()?;
                            }
                        }
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Unexpected element <{}> by parsing composite surface",
                                String::from_utf8_lossy(localname.as_ref().as_bytes())
                            )))
                        }
                    };
                }
                Ok(Some(Event::End(end))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(end.name());
                    if nsres == Bound(GML31_NS)
                        && localname.as_ref().as_bytes() == b"CompositeSurface"
                    {
                        return Ok(());
                    }
                }
                Ok(Some(Event::Text(_))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content".into(),
                    ))
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn parse_surface(&mut self) -> Result<(), ParseError> {
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());

                    match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"patches") => {
                            // Continue parsing - patches is the container
                        }
                        (Bound(GML31_NS), b"PolygonPatch") => {
                            self.parse_polygon()?;
                        }
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Unexpected element <{}> by parsing surface",
                                String::from_utf8_lossy(localname.as_ref().as_bytes())
                            )))
                        }
                    }
                }
                Ok(Some(Event::End(end))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(end.name());
                    if nsres == Bound(GML31_NS) && localname.as_ref().as_bytes() == b"patches" {
                        return Ok(());
                    }
                }
                Ok(Some(Event::Text(_))) => {
                    // Ignore whitespace text nodes
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn parse_surface_member(&mut self) -> Result<Option<LocalId>, ParseError> {
        let mut surface_id = None;
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    surface_id = extract_gmlid(&start, self.reader);
                    let poly_begin = self.state.geometry_collector.multipolygon.len();
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"Polygon") => self.parse_polygon()?,
                        (Bound(GML31_NS), b"CompositeSurface") => {
                            self.parse_composite_surface()?;
                        }
                        (Bound(GML31_NS), b"OrientableSurface") => {
                            let flip = is_negative_orientation(&start);
                            self.parse_orientable_surface(flip)?;
                        }
                        (Bound(GML31_NS), b"Surface") => {
                            self.parse_surface()?;
                        }
                        // (Bound(GML_NS), b"TriangulatedSurface") =>
                        // (Bound(GML_NS), b"Tin") =>
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Unexpected element <{}> by parsing surface member",
                                String::from_utf8_lossy(localname.as_ref().as_bytes())
                            )))
                        }
                    }

                    // record a partial surface span
                    if let Some(id) = surface_id.clone() {
                        let poly_end = self.state.geometry_collector.multipolygon.len() as u32;
                        if poly_end > poly_begin as u32 {
                            self.state
                                .geometry_collector
                                .surface_spans
                                .push(SurfaceSpan {
                                    id,
                                    start: poly_begin as u32,
                                    end: poly_end,
                                });
                        }
                    }
                }
                Ok(Some(Event::End(end))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(end.name());
                    if nsres == Bound(GML31_NS) && localname.as_ref().as_bytes() == b"surfaceMember"
                    {
                        return Ok(surface_id);
                    }
                }
                Ok(Some(Event::Text(_))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content".into(),
                    ))
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Parse and validate floating point coordinates from text, reject NaN
    fn parse_pos_list(text: &str, fp_buf: &mut Vec<f64>) -> Result<(), ParseError> {
        for s in text.split_ascii_whitespace() {
            match s.parse::<f64>() {
                Ok(v) if !v.is_nan() => {
                    fp_buf.push(v);
                }
                Ok(v) => {
                    return Err(ParseError::InvalidValue(format!(
                        "Non-finite coordinate value: '{}' (parsed as {}). Expected finite floating point number.",
                        s, v
                    )));
                }
                Err(_) => {
                    return Err(ParseError::InvalidValue(format!(
                        "Invalid floating point number: {s}"
                    )));
                }
            }
        }
        Ok(())
    }

    fn parse_point(&mut self) -> Result<(), ParseError> {
        let mut depth = 1;
        loop {
            match xml_text::read_resolved_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok((Bound(GML31_NS), Some(Event::Start(_)))) => {
                    depth += 1;
                }
                Ok((_, Some(Event::Start(start)))) => {
                    return Err(ParseError::SchemaViolation(format!(
                        "Only GML elements are allowed but found <{}>",
                        String::from_utf8_lossy(start.name().as_ref().as_bytes())
                    )));
                }
                Ok((_, Some(Event::End(_)))) => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(());
                    }
                }
                Ok((_, Some(Event::Text(text)))) => {
                    // check pos
                    if depth != 2 {
                        return Err(ParseError::SchemaViolation(
                            "Unexpected text content".into(),
                        ));
                    }
                    // parse coordinate
                    self.state.fp_buf.clear();
                    let unescaped_text = xml_text::unescape(&text)
                        .map_err(|e| ParseError::InvalidValue(format!("Unescape error: {e}")))?;
                    Self::parse_pos_list(&unescaped_text, &mut self.state.fp_buf)?;

                    if self.state.fp_buf.len() != 3 {
                        return Err(ParseError::InvalidValue(
                            "Point must have exactly 3 coordinates (x, y, z)".into(),
                        ));
                    }

                    let point = [
                        self.state.fp_buf[0],
                        self.state.fp_buf[1],
                        self.state.fp_buf[2],
                    ];

                    self.state.geometry_collector.add_point(point);
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn parse_linestring(&mut self, sink: &mut CurveSink) -> Result<(), ParseError> {
        self.parse_pos_list_element()?;
        let coords = self.state.fp_buf.as_chunks::<3>().0;
        match sink {
            CurveSink::LineStrings => {
                if !coords.is_empty() {
                    self.state
                        .geometry_collector
                        .add_linestring(coords.iter().copied());
                }
            }
            CurveSink::Ring(ring) => append_to_ring(ring, coords)?,
        }
        Ok(())
    }

    /// Parses the content of an element that holds a single <gml:posList>
    /// (e.g. LineString, LineStringSegment, LinearRing) into `self.state.fp_buf`.
    fn parse_pos_list_element(&mut self) -> Result<(), ParseError> {
        self.state.fp_buf.clear();
        let mut depth = 1;
        loop {
            match xml_text::read_resolved_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok((Bound(GML31_NS), Some(Event::Start(start))))
                    if depth == 1 && start.local_name().as_ref().as_bytes() == b"posList" =>
                {
                    depth += 1;
                }
                Ok((_, Some(Event::Start(start)))) => {
                    return Err(ParseError::SchemaViolation(format!(
                        "Expected <posList> but found <{}>",
                        String::from_utf8_lossy(start.name().as_ref().as_bytes())
                    )));
                }
                Ok((_, Some(Event::End(_)))) => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(());
                    }
                }
                Ok((_, Some(Event::Text(text)))) => {
                    if depth != 2 {
                        return Err(ParseError::SchemaViolation(format!(
                            "Unexpected text content: {:?}",
                            text
                        )));
                    }
                    let unescaped_text = xml_text::unescape(&text)
                        .map_err(|e| ParseError::InvalidValue(format!("Unescape error: {e}")))?;
                    Self::parse_pos_list(&unescaped_text, &mut self.state.fp_buf)?;
                    if !self.state.fp_buf.len().is_multiple_of(3) {
                        return Err(ParseError::InvalidValue(
                            "Length of coordinate numbers must be multiple of 3".into(),
                        ));
                    }
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn parse_orientable_surface(&mut self, flip: bool) -> Result<Option<LocalId>, ParseError> {
        let mut surface_id = None;
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(GML31_NS), b"baseSurface") => {
                            if let Some((file_url, id)) = extract_xlink_href(
                                &start,
                                self.reader,
                                self.state.context.source_url(),
                            ) {
                                let local_id = LocalId::from(id);
                                self.state.geometry_collector.pending_hrefs.push((
                                    file_url,
                                    local_id.clone(),
                                    flip,
                                ));
                                surface_id = Some(local_id);
                            }
                        }
                        _ => {
                            return Err(ParseError::SchemaViolation(
                                "Unexpected element. Because only base surface".into(),
                            ))
                        }
                    };
                }
                Ok(Some(Event::End(_))) => return Ok(surface_id),
                Ok(Some(Event::Text(_))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content".into(),
                    ))
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn parse_polygon(&mut self) -> Result<(), ParseError> {
        let mut seen_exterior = false;
        loop {
            match xml_text::read_resolved_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok((Bound(GML31_NS), Some(Event::Start(start)))) => {
                    let is_exterior = match start.local_name().as_ref().as_bytes() {
                        b"exterior" if seen_exterior => {
                            return Err(ParseError::SchemaViolation(
                                "Exterior ring is expected only once".into(),
                            ));
                        }
                        b"exterior" => {
                            seen_exterior = true;
                            true
                        }
                        b"interior" if !seen_exterior => {
                            return Err(ParseError::SchemaViolation(
                                "Exterior ring is expected before interior".into(),
                            ));
                        }
                        b"interior" => false,
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Expected <exterior> or <interior> but found <{}>",
                                String::from_utf8_lossy(start.name().as_ref().as_bytes())
                            )));
                        }
                    };
                    self.parse_polygon_boundary(is_exterior)?;
                }
                Ok((_, Some(Event::Start(start)))) => {
                    return Err(ParseError::SchemaViolation(format!(
                        "Only GML elements are allowed but found <{}>",
                        String::from_utf8_lossy(start.name().as_ref().as_bytes())
                    )));
                }
                Ok((_, Some(Event::End(_)))) => return Ok(()),
                Ok((_, Some(Event::Text(_)))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content".into(),
                    ));
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Parses the content of <gml:exterior> or <gml:interior> and adds its ring to the collector
    fn parse_polygon_boundary(&mut self, is_exterior: bool) -> Result<(), ParseError> {
        loop {
            match xml_text::read_resolved_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok((Bound(GML31_NS), Some(Event::Start(start)))) => {
                    let ring_id = extract_gmlid(&start, self.reader);
                    match start.local_name().as_ref().as_bytes() {
                        b"LinearRing" => {
                            self.parse_pos_list_element()?;
                            if !self.state.fp_buf.is_empty() {
                                let coords = self.state.fp_buf.as_chunks::<3>().0.iter().copied();
                                add_ring(
                                    &mut self.state.geometry_collector,
                                    is_exterior,
                                    coords,
                                    ring_id,
                                );
                            }
                        }
                        b"Ring" => {
                            let ring = self.parse_ring()?;
                            add_ring(
                                &mut self.state.geometry_collector,
                                is_exterior,
                                ring,
                                ring_id,
                            );
                        }
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Expected <LinearRing> or <Ring> but found <{}>",
                                String::from_utf8_lossy(start.name().as_ref().as_bytes())
                            )));
                        }
                    }
                }
                Ok((_, Some(Event::Start(start)))) => {
                    return Err(ParseError::SchemaViolation(format!(
                        "Only GML elements are allowed but found <{}>",
                        String::from_utf8_lossy(start.name().as_ref().as_bytes())
                    )));
                }
                Ok((_, Some(Event::End(_)))) => return Ok(()),
                Ok((_, Some(Event::Text(_)))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content".into(),
                    ));
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Parses the content of <gml:Ring> into a closed coordinate sequence
    ///
    /// The curve members (LineString, or Curve made of LineStringSegments) are
    /// concatenated. Each member must start where the previous one ended; the
    /// duplicated joint point is dropped.
    fn parse_ring(&mut self) -> Result<Vec<[f64; 3]>, ParseError> {
        let mut ring: Vec<[f64; 3]> = Vec::new();
        loop {
            match xml_text::read_resolved_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok((Bound(GML31_NS), Some(Event::Start(start))))
                    if start.local_name().as_ref().as_bytes() == b"curveMember" =>
                {
                    let len = ring.len();
                    self.parse_curve_member(&mut CurveSink::Ring(&mut ring))?;
                    if ring.len() == len {
                        return Err(ParseError::SchemaViolation(
                            "curveMember in Ring must contain an inline curve".into(),
                        ));
                    }
                }
                Ok((_, Some(Event::Start(start)))) => {
                    return Err(ParseError::SchemaViolation(format!(
                        "Expected <curveMember> in Ring but found <{}>",
                        String::from_utf8_lossy(start.name().as_ref().as_bytes())
                    )));
                }
                Ok((_, Some(Event::End(_)))) => break,
                Ok((_, Some(Event::Text(_)))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content".into(),
                    ));
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }

        if ring.first() != ring.last() || ring.len() < 4 {
            return Err(ParseError::InvalidValue(
                "Ring must be closed and have at least 4 points".into(),
            ));
        }
        Ok(ring)
    }

    /// Parses <app:target> of ParameterizedTexture
    pub(crate) fn parse_texture_association(&mut self) -> Result<TextureAssociation, ParseError> {
        // uri attribute (required)
        let mut target = None;
        if let Some(start) = &self.state.current_start {
            for attr in start.attributes().flatten() {
                if attr.key.as_ref().as_bytes() == b"uri" {
                    target = Some(LocalId::parse_attribute_value(
                        std::str::from_utf8(attr.value.as_ref().as_bytes()).unwrap(),
                        &mut self.state.context,
                    )?);
                }
            }
        }

        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(APP_2_NS), b"TexCoordList") => {
                            let mut tex_coords = TexCoordList {
                                target: target.take().unwrap(),
                                ..Default::default()
                            };
                            self.parse_tex_coord_list(&mut tex_coords)?;
                            return Ok(TextureAssociation::TexCoordList(tex_coords));
                        }
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "TexCoordList is expected but found <{}>",
                                String::from_utf8_lossy(start.name().as_ref().as_bytes())
                            )))
                        }
                    };
                }
                Ok(Some(Event::End(_))) => break,
                Ok(Some(Event::Text(_))) => {
                    return Err(ParseError::SchemaViolation(
                        "Unexpected text content".into(),
                    ))
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }

        Err(ParseError::SchemaViolation(
            "Expected <app:TexCoordList> or <app:TexCoordGen> but not found".into(),
        ))
    }

    fn parse_tex_coord_list(&mut self, tex_coords: &mut TexCoordList) -> Result<(), ParseError> {
        let mut inside_coordinates = false;
        let mut ring = None;
        let mut coords = None;
        loop {
            match xml_text::read_trimmed_event_into(self.reader, &mut self.state.buf1) {
                Ok(Some(Event::Start(start))) => {
                    if inside_coordinates {
                        return Err(ParseError::SchemaViolation(format!(
                            "Unexpected elements <{}> inside <app:textureCoordinates>",
                            String::from_utf8_lossy(start.name().as_ref().as_bytes())
                        )));
                    }

                    let (nsres, localname) = self.reader.resolver().resolve_element(start.name());
                    match (nsres, localname.as_ref().as_bytes()) {
                        (Bound(APP_2_NS), b"textureCoordinates") => {
                            inside_coordinates = true;
                            for attr in start.attributes().flatten() {
                                if attr.key.as_ref().as_bytes() == b"ring" {
                                    ring = Some(LocalId::parse_attribute_value(
                                        std::str::from_utf8(attr.value.as_ref().as_bytes())
                                            .unwrap(),
                                        &mut self.state.context,
                                    )?);
                                }
                            }

                            if ring.is_none() {
                                return Err(ParseError::SchemaViolation(
                                    "<app:textureCoordinates> must have a 'ring' attribute.".into(),
                                ));
                            }
                        }
                        _ => {
                            return Err(ParseError::SchemaViolation(format!(
                                "Unexpected elements <{}> inside <app:TexCoordList>",
                                String::from_utf8_lossy(start.name().as_ref().as_bytes())
                            )));
                        }
                    };
                }
                Ok(Some(Event::End(_))) => match inside_coordinates {
                    true => {
                        tex_coords.rings.push(ring.take().ok_or_else(|| {
                            ParseError::SchemaViolation(
                                "<app:textureCoordinates> must have a 'ring' attribute.".into(),
                            )
                        })?);
                        let a = coords.take().ok_or_else(|| {
                            ParseError::SchemaViolation(
                                "<app:textureCoordinates> must have a <app:textureCoordinate>."
                                    .into(),
                            )
                        })?;
                        tex_coords.coords_list.push(a);
                        inside_coordinates = false;
                    }
                    false => {
                        break;
                    }
                },
                Ok(Some(Event::Text(text))) => {
                    if !inside_coordinates {
                        return Err(ParseError::SchemaViolation(
                            "Unexpected text content".into(),
                        ));
                    }

                    self.state.fp_buf.clear();
                    let unescaped_text = xml_text::unescape(&text)
                        .map_err(|e| ParseError::InvalidValue(format!("Unescape error: {e}")))?;
                    for s in unescaped_text.split_ascii_whitespace() {
                        if let Ok(v) = s.parse() {
                            self.state.fp_buf.push(v);
                        } else {
                            return Err(ParseError::InvalidValue(format!(
                                "Invalid floating point number: {s}"
                            )));
                        }
                    }

                    if !self.state.fp_buf.len().is_multiple_of(2) {
                        return Err(ParseError::InvalidValue(
                            "Length of UV coordinates must be multiple of 2".into(),
                        ));
                    }

                    // Remove the closing point. It pairs with the ring's closing vertex,
                    // which is dropped too, so it is removed even when it differs
                    // from the first (e.g. by rounding).
                    let len = self.state.fp_buf.len();
                    if len < 4 {
                        return Err(ParseError::InvalidValue(format!(
                            "At least 2 UV coords are expected: {:?}",
                            self.state.fp_buf
                        )));
                    }
                    let (first, last) = (&self.state.fp_buf[..2], &self.state.fp_buf[len - 2..]);
                    if (first[0] - last[0]).abs() > UV_CLOSING_TOLERANCE
                        || (first[1] - last[1]).abs() > UV_CLOSING_TOLERANCE
                    {
                        log::warn!(
                            "UV coords of ring {:?} are expected to end with the first coord {first:?}, but end with {last:?}. The last coord is dropped as the closing point anyway.",
                            ring.as_ref().map(|r: &LocalId| r.0.as_str())
                        );
                    }
                    self.state.fp_buf.truncate(len - 2);

                    coords = Some(mem::take(&mut self.state.fp_buf));
                }
                Ok(_) => (),
                Err(e) => return Err(e.into()),
            }
        }

        Ok(())
    }
}

fn is_negative_orientation(start: &BytesStart) -> bool {
    start
        .attributes()
        .flatten()
        .any(|a| a.key.as_ref() == "orientation" && a.value.as_ref() == "-")
}

fn extract_gmlid(start: &BytesStart, reader: &NsReader<impl BufRead>) -> Option<LocalId> {
    for attr in start.attributes().flatten() {
        let (nsres, localname) = reader.resolver().resolve_attribute(attr.key);
        if nsres == Bound(GML31_NS) && localname.as_ref().as_bytes() == b"id" {
            let id = String::from_utf8_lossy(attr.value.as_ref().as_bytes()).to_string();
            return Some(LocalId::from(id));
        }
    }
    None
}

fn extract_xlink_href(
    start: &BytesStart,
    reader: &NsReader<impl BufRead>,
    source_uri: &Url,
) -> Option<(Option<Url>, String)> {
    for attr in start.attributes().flatten() {
        let (nsres, localname) = reader.resolver().resolve_attribute(attr.key);
        if nsres == Bound(XLINK_NS) && localname.as_ref().as_bytes() == b"href" {
            let href = String::from_utf8_lossy(attr.value.as_ref().as_bytes());
            if let Some(fragment) = href.strip_prefix('#') {
                return Some((None, fragment.to_string()));
            } else if let Some(pos) = href.find('#') {
                let file_url = source_uri.join(&href[..pos]).ok()?;
                if file_url == *source_uri {
                    return Some((None, href[pos + 1..].to_string()));
                }
                return Some((Some(file_url), href[pos + 1..].to_string()));
            }
        }
    }
    None
}

/// Destination of the coordinates of parsed curves
enum CurveSink<'a> {
    /// Each curve is added to the geometry collector as a linestring
    LineStrings,
    /// Curves are concatenated into a single ring
    Ring(&'a mut Vec<[f64; 3]>),
}

/// Appends a curve to a ring being built. The curve must start where the ring ends.
fn append_to_ring(ring: &mut Vec<[f64; 3]>, coords: &[[f64; 3]]) -> Result<(), ParseError> {
    let mut coords = coords.iter().copied();
    if let Some(last) = ring.last().copied() {
        let first = coords.next();
        if first != Some(last) {
            return Err(ParseError::InvalidValue(format!(
                "Curve members of Ring are not connected: {last:?} -> {first:?}"
            )));
        }
    }
    ring.extend(coords);
    Ok(())
}

fn add_ring(
    collector: &mut GeometryCollector,
    is_exterior: bool,
    ring: impl IntoIterator<Item = [f64; 3]>,
    ring_id: Option<LocalId>,
) {
    if is_exterior {
        // add a new polygon
        collector.add_exterior_ring(ring, ring_id);
    } else {
        // append an interior ring
        collector.add_interior_ring(ring, ring_id);
    }
}

fn expect_start<R: BufRead>(
    reader: &mut NsReader<R>,
    buf: &mut Vec<u8>,
    expect_ns: Namespace,
    expect_name: &[u8],
) -> Result<bool, ParseError> {
    loop {
        match xml_text::read_trimmed_event_into(reader, buf) {
            Ok(Some(Event::Start(start))) => {
                let (nsres, localname) = reader.resolver().resolve_element(start.name());
                if nsres == Bound(expect_ns) && localname.as_ref().as_bytes() == expect_name {
                    return Ok(true);
                } else {
                    return Err(ParseError::SchemaViolation(format!(
                        "Expected <{}> but found <{}>",
                        String::from_utf8_lossy(expect_name),
                        String::from_utf8_lossy(localname.as_ref().as_bytes())
                    )));
                }
            }
            Ok(Some(Event::End(_))) => {
                return Ok(false);
            }
            Ok(Some(Event::Text(_))) => {
                return Err(ParseError::SchemaViolation(format!(
                    "start tag <{}> is expected",
                    String::from_utf8_lossy(expect_name)
                )))
            }
            Ok(_) => (),
            Err(e) => return Err(e.into()),
        }
    }
}

fn expect_end<R: BufRead>(reader: &mut NsReader<R>, buf: &mut Vec<u8>) -> Result<(), ParseError> {
    loop {
        match xml_text::read_trimmed_event_into(reader, buf) {
            Ok(Some(Event::End(_))) => return Ok(()),
            Ok(Some(Event::Start(_))) => {
                return Err(ParseError::SchemaViolation("End tag is expected".into()))
            }
            Ok(_) => (),
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(doc: &str, f: impl Fn(&mut SubTreeReader<std::io::Cursor<&str>>)) {
        let mut reader = quick_xml::NsReader::from_reader(std::io::Cursor::new(doc));
        let mut citygml_reader = CityGmlReader::new(ParseContext::default());
        let mut subtree_reader = citygml_reader
            .start_root(&mut reader)
            .expect("Failed to start root");
        f(&mut subtree_reader);
    }

    #[test]
    fn parse_text() {
        parse(
            r#"
            <foo>bar</foo>
        "#,
            |sr| {
                assert_eq!(sr.parse_text().unwrap(), "bar");
            },
        );
    }

    #[test]
    fn parse_text_invalid() {
        parse(
            r#"
            <foo><unexpected></unexpected></foo>
        "#,
            |sr| {
                sr.parse_text().expect_err("error expected");
            },
        );
    }

    #[test]
    fn parse_point() {
        parse(
            r#"
            <gml:Point xmlns:gml="http://www.opengis.net/gml">
                <gml:pos>139.75 35.68 10.5</gml:pos>
            </gml:Point>
        "#,
            |sr| {
                sr.parse_point().expect("Failed to parse point");
                let geometries = sr.collect_geometries(None);
                assert_eq!(geometries.multipoint.len(), 1);
                assert_eq!(geometries.vertices.len(), 1);
                assert_eq!(geometries.vertices[0], [139.75, 35.68, 10.5]);
            },
        );
    }

    #[test]
    fn parse_point_invalid_coord_count() {
        parse(
            r#"
            <gml:Point xmlns:gml="http://www.opengis.net/gml">
                <gml:pos>139.75 35.68</gml:pos>
            </gml:Point>
        "#,
            |sr| {
                sr.parse_point()
                    .expect_err("Should fail with only 2 coordinates");
            },
        );
    }

    #[test]
    fn parse_point_invalid_number() {
        parse(
            r#"
            <gml:Point xmlns:gml="http://www.opengis.net/gml">
                <gml:pos>invalid 35.68 10.5</gml:pos>
            </gml:Point>
        "#,
            |sr| {
                sr.parse_point()
                    .expect_err("Should fail with invalid number");
            },
        );
    }

    #[test]
    fn parse_point_with_nan() {
        parse(
            r#"
            <gml:Point xmlns:gml="http://www.opengis.net/gml">
                <gml:pos>1.0 2.0 NaN</gml:pos>
            </gml:Point>
        "#,
            |sr| {
                sr.parse_point().expect_err("Should fail with NaN");
            },
        );
    }

    #[test]
    fn parse_linestring_valid() {
        parse(
            r#"
            <gml:LineString xmlns:gml="http://www.opengis.net/gml">
                <gml:posList>1.0 2.0 3.0 4.0 5.0 6.0</gml:posList>
            </gml:LineString>
        "#,
            |sr| {
                sr.parse_linestring(&mut CurveSink::LineStrings)
                    .expect("Should parse valid linestring");
            },
        );
    }

    #[test]
    fn parse_linestring_with_nan() {
        parse(
            r#"
            <gml:LineString xmlns:gml="http://www.opengis.net/gml">
                <gml:posList>1.0 2.0 3.0 4.0 5.0 NaN</gml:posList>
            </gml:LineString>
        "#,
            |sr| {
                sr.parse_linestring(&mut CurveSink::LineStrings)
                    .expect_err("Should fail with NaN");
            },
        );
    }

    #[test]
    fn parse_polygon_valid() {
        parse(
            r#"
            <gml:Polygon xmlns:gml="http://www.opengis.net/gml">
                <gml:exterior>
                    <gml:LinearRing>
                        <gml:posList>0.0 0.0 0.0 1.0 0.0 0.0 0.0 1.0 0.0 0.0 0.0 0.0</gml:posList>
                    </gml:LinearRing>
                </gml:exterior>
            </gml:Polygon>
        "#,
            |sr| {
                sr.parse_polygon().expect("Should parse valid polygon");
            },
        );
    }

    #[test]
    fn parse_polygon_with_ring() {
        // An interior gml:Ring made of a LineString and a Curve that join at (1 1 0) and (2 1 0)
        parse(
            r#"
            <gml:Polygon xmlns:gml="http://www.opengis.net/gml">
                <gml:exterior>
                    <gml:LinearRing>
                        <gml:posList>0 0 0 3 0 0 3 3 0 0 3 0 0 0 0</gml:posList>
                    </gml:LinearRing>
                </gml:exterior>
                <gml:interior>
                    <gml:Ring gml:id="ring1">
                        <gml:curveMember>
                            <gml:LineString>
                                <gml:posList>1 1 0 1 2 0 2 2 0</gml:posList>
                            </gml:LineString>
                        </gml:curveMember>
                        <gml:curveMember>
                            <gml:Curve>
                                <gml:segments>
                                    <gml:LineStringSegment>
                                        <gml:posList>2 2 0 2 1 0</gml:posList>
                                    </gml:LineStringSegment>
                                    <gml:LineStringSegment>
                                        <gml:posList>2 1 0 1 1 0</gml:posList>
                                    </gml:LineStringSegment>
                                </gml:segments>
                            </gml:Curve>
                        </gml:curveMember>
                    </gml:Ring>
                </gml:interior>
            </gml:Polygon>
        "#,
            |sr| {
                sr.parse_polygon().expect("Should parse polygon with Ring");
                let geometries = sr.collect_geometries(None);
                assert_eq!(geometries.multipolygon.len(), 1);
                let poly = geometries.multipolygon.get(0);
                assert_eq!(poly.exterior().len(), 4);
                let interiors: Vec<_> = poly.interiors().collect();
                assert_eq!(interiors.len(), 1);
                // the closing point is dropped by the collector
                let hole: Vec<[f64; 3]> = interiors[0]
                    .iter()
                    .map(|i| geometries.vertices[i as usize])
                    .collect();
                assert_eq!(
                    hole,
                    vec![[1., 1., 0.], [1., 2., 0.], [2., 2., 0.], [2., 1., 0.]]
                );
            },
        );
    }

    #[test]
    fn parse_polygon_with_disconnected_ring() {
        parse(
            r#"
            <gml:Polygon xmlns:gml="http://www.opengis.net/gml">
                <gml:exterior>
                    <gml:Ring>
                        <gml:curveMember>
                            <gml:LineString>
                                <gml:posList>0 0 0 1 0 0 1 1 0</gml:posList>
                            </gml:LineString>
                        </gml:curveMember>
                        <gml:curveMember>
                            <gml:LineString>
                                <gml:posList>1 2 0 0 1 0 0 0 0</gml:posList>
                            </gml:LineString>
                        </gml:curveMember>
                    </gml:Ring>
                </gml:exterior>
            </gml:Polygon>
        "#,
            |sr| {
                let err = sr
                    .parse_polygon()
                    .expect_err("Should fail with disconnected curve members");
                assert!(format!("{err:?}").contains("not connected"), "{err:?}");
            },
        );
    }

    #[test]
    fn parse_polygon_with_unclosed_ring() {
        parse(
            r#"
            <gml:Polygon xmlns:gml="http://www.opengis.net/gml">
                <gml:exterior>
                    <gml:Ring>
                        <gml:curveMember>
                            <gml:LineString>
                                <gml:posList>0 0 0 1 0 0 1 1 0 0 1 0</gml:posList>
                            </gml:LineString>
                        </gml:curveMember>
                    </gml:Ring>
                </gml:exterior>
            </gml:Polygon>
        "#,
            |sr| {
                let err = sr
                    .parse_polygon()
                    .expect_err("Should fail with an unclosed ring");
                assert!(format!("{err:?}").contains("must be closed"), "{err:?}");
            },
        );
    }

    #[test]
    fn parse_polygon_with_ring_href_member() {
        parse(
            r##"
            <gml:Polygon xmlns:gml="http://www.opengis.net/gml" xmlns:xlink="http://www.w3.org/1999/xlink">
                <gml:exterior>
                    <gml:Ring>
                        <gml:curveMember xlink:href="#curve1"/>
                    </gml:Ring>
                </gml:exterior>
            </gml:Polygon>
        "##,
            |sr| {
                let err = sr
                    .parse_polygon()
                    .expect_err("Should fail with a curveMember by reference");
                assert!(format!("{err:?}").contains("inline curve"), "{err:?}");
            },
        );
    }

    #[test]
    fn parse_solid_with_triangulated_surface() {
        parse(
            r#"
            <gml:Solid xmlns:gml="http://www.opengis.net/gml">
                <gml:exterior>
                    <gml:TriangulatedSurface>
                        <gml:trianglePatches>
                            <gml:Triangle>
                                <gml:exterior>
                                    <gml:LinearRing>
                                        <gml:posList>0 0 0 1 0 0 0 1 0 0 0 0</gml:posList>
                                    </gml:LinearRing>
                                </gml:exterior>
                            </gml:Triangle>
                            <gml:Triangle>
                                <gml:exterior>
                                    <gml:LinearRing>
                                        <gml:posList>1 0 0 1 1 0 0 1 0 1 0 0</gml:posList>
                                    </gml:LinearRing>
                                </gml:exterior>
                            </gml:Triangle>
                        </gml:trianglePatches>
                    </gml:TriangulatedSurface>
                </gml:exterior>
            </gml:Solid>
        "#,
            |sr| {
                sr.parse_solid()
                    .expect("Should parse Solid with TriangulatedSurface");
                let geometries = sr.collect_geometries(None);
                assert_eq!(geometries.multipolygon.len(), 2);
            },
        );
    }

    #[test]
    fn parse_geometry_prop_with_triangulated_surface() {
        parse(
            r#"
            <bldg:lod1Geometry xmlns:gml="http://www.opengis.net/gml" xmlns:bldg="http://www.opengis.net/citygml/building/2.0">
                <gml:TriangulatedSurface>
                    <gml:trianglePatches>
                        <gml:Triangle>
                            <gml:exterior>
                                <gml:LinearRing>
                                    <gml:posList>0 0 0 1 0 0 0 1 0 0 0 0</gml:posList>
                                </gml:LinearRing>
                            </gml:exterior>
                        </gml:Triangle>
                    </gml:trianglePatches>
                </gml:TriangulatedSurface>
            </bldg:lod1Geometry>
        "#,
            |sr| {
                let mut geomrefs = GeometryRefs::new();
                sr.parse_geometry_prop(&mut geomrefs, 1, None, None, None)
                    .expect("Should parse TriangulatedSurface in a geometry property");
                assert_eq!(geomrefs.len(), 1);
                assert_eq!(geomrefs[0].ty, GeometryType::Triangle);
                assert_eq!(geomrefs[0].len, 1);
            },
        );
    }

    #[test]
    fn parse_tin_with_trailing_elements() {
        // gml:Tin has stopLines, breakLines, maxLength and controlPoint after trianglePatches
        parse(
            r#"
            <gml:Solid xmlns:gml="http://www.opengis.net/gml">
                <gml:exterior>
                    <gml:Tin>
                        <gml:trianglePatches>
                            <gml:Triangle>
                                <gml:exterior>
                                    <gml:LinearRing>
                                        <gml:posList>0 0 0 1 0 0 0 1 0 0 0 0</gml:posList>
                                    </gml:LinearRing>
                                </gml:exterior>
                            </gml:Triangle>
                        </gml:trianglePatches>
                        <gml:stopLines>
                            <gml:LineStringSegment>
                                <gml:posList>0 0 0 1 0 0</gml:posList>
                            </gml:LineStringSegment>
                        </gml:stopLines>
                        <gml:breakLines>
                            <gml:LineStringSegment>
                                <gml:posList>0 0 0 0 1 0</gml:posList>
                            </gml:LineStringSegment>
                        </gml:breakLines>
                        <gml:maxLength uom="m">10</gml:maxLength>
                        <gml:controlPoint>
                            <gml:posList>0 0 0 1 0 0 0 1 0</gml:posList>
                        </gml:controlPoint>
                    </gml:Tin>
                </gml:exterior>
            </gml:Solid>
        "#,
            |sr| {
                sr.parse_solid()
                    .expect("Should parse Solid with Tin having trailing elements");
                let geometries = sr.collect_geometries(None);
                assert_eq!(geometries.multipolygon.len(), 1);
            },
        );
    }

    #[test]
    fn parse_curve_prop_accepts_only_its_curve_type() {
        for (curve, composite) in [
            ("MultiCurve", false),
            ("CompositeCurve", true),
            ("MultiCurve", true),
            ("CompositeCurve", false),
        ] {
            let expected = composite == (curve == "CompositeCurve");
            let doc = format!(
                r#"
                <uro:lod2Network xmlns:gml="http://www.opengis.net/gml" xmlns:uro="https://www.geospatial.jp/iur/uro/3.1">
                    <gml:{curve} gml:id="c1">
                        <gml:curveMember>
                            <gml:LineString>
                                <gml:posList>0 0 0 1 0 0</gml:posList>
                            </gml:LineString>
                        </gml:curveMember>
                    </gml:{curve}>
                </uro:lod2Network>
            "#
            );
            parse(&doc, |sr| {
                let mut geomrefs = GeometryRefs::new();
                let result = sr.parse_curve_prop(&mut geomrefs, 2, None, None, None, composite);
                if !expected {
                    assert!(
                        result.is_err(),
                        "Should reject {curve} (composite: {composite})"
                    );
                    return;
                }
                result.unwrap_or_else(|e| panic!("Should parse {curve}: {e:?}"));
                assert_eq!(geomrefs.len(), 1);
                assert_eq!(geomrefs[0].ty, GeometryType::Curve);
                assert_eq!(geomrefs[0].id, Some(LocalId::new("c1")));
            });
        }
    }

    #[test]
    fn parse_curve_prop_accepts_geometric_complex_of_curves() {
        let doc = r#"
            <tran:lod0Network xmlns:gml="http://www.opengis.net/gml" xmlns:tran="http://www.opengis.net/citygml/transportation/2.0">
                <gml:GeometricComplex gml:id="gc1">
                    <gml:element>
                        <gml:CompositeCurve>
                            <gml:curveMember>
                                <gml:LineString>
                                    <gml:posList>0 0 0 1 0 0</gml:posList>
                                </gml:LineString>
                            </gml:curveMember>
                        </gml:CompositeCurve>
                    </gml:element>
                    <gml:element>
                        <gml:LineString>
                            <gml:posList>0 1 0 1 1 0 2 1 0</gml:posList>
                        </gml:LineString>
                    </gml:element>
                </gml:GeometricComplex>
            </tran:lod0Network>
        "#;
        parse(doc, |sr| {
            let mut geomrefs = GeometryRefs::new();
            sr.parse_curve_prop(&mut geomrefs, 0, None, None, None, true)
                .expect("Should parse GeometricComplex");
            assert_eq!(geomrefs.len(), 1);
            assert_eq!(geomrefs[0].ty, GeometryType::Curve);
            assert_eq!(geomrefs[0].id, Some(LocalId::new("gc1")));
            assert_eq!(geomrefs[0].len, 2);
            let lines = &sr.state.geometry_collector.multilinestring;
            assert_eq!(lines.len(), 2);
            let lens: Vec<usize> = lines.iter().map(|l| l.len()).collect();
            assert_eq!(lens, vec![2, 3]);
        });
    }

    #[test]
    fn parse_curve_prop_rejects_geometric_complex_with_non_curves() {
        let doc = r#"
            <tran:lod0Network xmlns:gml="http://www.opengis.net/gml" xmlns:tran="http://www.opengis.net/citygml/transportation/2.0">
                <gml:GeometricComplex>
                    <gml:element>
                        <gml:Point>
                            <gml:pos>0 0 0</gml:pos>
                        </gml:Point>
                    </gml:element>
                </gml:GeometricComplex>
            </tran:lod0Network>
        "#;
        parse(doc, |sr| {
            let mut geomrefs = GeometryRefs::new();
            sr.parse_curve_prop(&mut geomrefs, 0, None, None, None, true)
                .expect_err("Should reject a Point in GeometricComplex");
        });
    }

    #[test]
    fn parse_curve_prop_rejects_geometric_complex_for_multi_curve() {
        let doc = r#"
            <uro:lod2Network xmlns:gml="http://www.opengis.net/gml" xmlns:uro="https://www.geospatial.jp/iur/uro/3.1">
                <gml:GeometricComplex>
                    <gml:element>
                        <gml:LineString>
                            <gml:posList>0 0 0 1 0 0</gml:posList>
                        </gml:LineString>
                    </gml:element>
                </gml:GeometricComplex>
            </uro:lod2Network>
        "#;
        parse(doc, |sr| {
            let mut geomrefs = GeometryRefs::new();
            sr.parse_curve_prop(&mut geomrefs, 2, None, None, None, false)
                .expect_err("Should reject GeometricComplex for a MultiCurve property");
        });
    }

    #[test]
    fn parse_polygon_with_nan() {
        parse(
            r#"
            <gml:Polygon xmlns:gml="http://www.opengis.net/gml">
                <gml:exterior>
                    <gml:LinearRing>
                        <gml:posList>0.0 0.0 0.0 1.0 0.0 NaN 0.0 1.0 0.0 0.0 0.0 0.0</gml:posList>
                    </gml:LinearRing>
                </gml:exterior>
            </gml:Polygon>
        "#,
            |sr| {
                sr.parse_polygon().expect_err("Should fail with NaN");
            },
        );
    }

    #[test]
    fn pos_list_with_character_references_is_read_whole() {
        // Since quick-xml 0.38 a reference splits the text into several events; the
        // coordinates are read from the joined, unescaped text as with quick-xml 0.37.
        parse(
            r#"
            <gml:curveMembers xmlns:gml="http://www.opengis.net/gml">
                <gml:LineString>
                    <gml:posList>1&#46;5&#32;2.0 3.0&#x20;4.0 5.0&#10;6.0</gml:posList>
                </gml:LineString>
            </gml:curveMembers>
        "#,
            |sr| {
                sr.parse_curve_members(&mut CurveSink::LineStrings)
                    .expect("Should parse a posList with character references");
                let geometries = sr.collect_geometries(None);
                assert_eq!(geometries.vertices, [[1.5, 2.0, 3.0], [4.0, 5.0, 6.0]]);
            },
        );
    }

    #[test]
    fn parse_curve_members_with_linestrings() {
        parse(
            r#"
            <gml:curveMembers xmlns:gml="http://www.opengis.net/gml">
                <gml:LineString>
                    <gml:posList>1.0 2.0 3.0 4.0 5.0 6.0</gml:posList>
                </gml:LineString>
                <gml:LineString>
                    <gml:posList>7.0 8.0 9.0 10.0 11.0 12.0</gml:posList>
                </gml:LineString>
            </gml:curveMembers>
        "#,
            |sr| {
                sr.parse_curve_members(&mut CurveSink::LineStrings)
                    .expect("Should parse curveMembers with LineStrings");
                let geometries = sr.collect_geometries(None);
                assert_eq!(geometries.multilinestring.len(), 2);
            },
        );
    }

    #[test]
    fn cross_file_feature_href_collected_same_file_not() {
        use std::cell::Cell;
        let logic_calls = Cell::new(0u32);
        parse(
            r##"<root xmlns:xlink="http://www.w3.org/1999/xlink">
                <a xlink:href="other.gml#cross"/>
                <b xlink:href="#local"/>
            </root>"##,
            |sr| {
                sr.parse_children(|_| {
                    logic_calls.set(logic_calls.get() + 1);
                    Ok(())
                })
                .expect("parse_children failed");
                let hrefs = sr.collect_feature_hrefs();
                // cross-file ref is collected; same-file ref is left to logic
                assert_eq!(hrefs.len(), 1);
                assert_eq!(hrefs[0].0.as_str(), "file:///other.gml");
                assert_eq!(hrefs[0].1, "cross");
                assert_eq!(logic_calls.get(), 1); // only <b> reached logic
            },
        );
    }

    #[test]
    fn self_file_href_does_not_deadlock_in_resolve_cross_file_refs() {
        // Before fix: xlink:href="city.gml#poly1" with source "file:///city.gml" is
        // parsed as a cross-file ref (Some(file_url)). The caller write-locks the
        // GeometryStore and adds it to the registry; resolve_cross_file_refs then
        // tries to read-lock the same Arc → deadlock.
        // After fix: the parser normalises it to (None, ...) so it is resolved as a
        // same-file ref and resolve_cross_file_refs never touches the registry entry.
        use std::sync::{Arc, RwLock};

        let source_url = Url::parse("file:///city.gml").unwrap();
        let doc = r##"<root xmlns:gml="http://www.opengis.net/gml"
                           xmlns:xlink="http://www.w3.org/1999/xlink">
            <gml:MultiSurface>
                <gml:surfaceMember xlink:href="city.gml#poly1"/>
            </gml:MultiSurface>
        </root>"##;
        let mut reader = quick_xml::NsReader::from_reader(std::io::Cursor::new(doc));
        let mut citygml_reader = CityGmlReader::new(ParseContext::new(
            source_url.clone(),
            &codelist::NoopResolver {},
        ));
        let mut sr = citygml_reader.start_root(&mut reader).unwrap();
        let mut geomrefs: GeometryRefs = Vec::new();
        sr.parse_geometric_attr(&mut geomrefs, 2, GeometryParseType::MultiSurface)
            .unwrap();
        let store = Arc::new(RwLock::new(sr.collect_geometries(None)));

        // Simulate how the caller registers the store in the geometry registry.
        let mut poly_url = source_url.clone();
        poly_url.set_fragment(Some("poly1"));
        let mut registry = std::collections::HashMap::new();
        registry.insert(poly_url, Arc::clone(&store));

        // Caller write-locks the store before calling resolve_cross_file_refs.
        let mut guard = store.write().unwrap();
        // Before fix: deadlocks here. After fix: returns immediately (ref resolved
        // as same-file by the parser, no cross-file entry to process).
        guard.resolve_cross_file_refs(&mut geomrefs, &registry);
    }

    #[test]
    fn parse_curve_members_with_curves() {
        parse(
            r#"
            <gml:curveMembers xmlns:gml="http://www.opengis.net/gml">
                <gml:Curve>
                    <gml:segments>
                        <gml:LineStringSegment>
                            <gml:posList>1.0 2.0 3.0 4.0 5.0 6.0</gml:posList>
                        </gml:LineStringSegment>
                    </gml:segments>
                </gml:Curve>
                <gml:Curve>
                    <gml:segments>
                        <gml:LineStringSegment>
                            <gml:posList>7.0 8.0 9.0 10.0 11.0 12.0</gml:posList>
                        </gml:LineStringSegment>
                    </gml:segments>
                </gml:Curve>
            </gml:curveMembers>
        "#,
            |sr| {
                sr.parse_curve_members(&mut CurveSink::LineStrings)
                    .expect("Should parse curveMembers with Curves");
                let geometries = sr.collect_geometries(None);
                assert_eq!(geometries.multilinestring.len(), 2);
            },
        );
    }

    #[test]
    fn cross_file_href_with_gmlid_returns_error() {
        // An element that has BOTH gml:id AND a cross-file xlink:href is ambiguous:
        // the gml:id push goes onto feature_stack, but skip_current_element() consumes
        // the End event internally so the entry is never popped. The next sibling at
        // the same depth then inherits the stale feature_id.
        let doc = r#"<root xmlns:gml="http://www.opengis.net/gml"
                           xmlns:xlink="http://www.w3.org/1999/xlink">
            <child gml:id="BUILDING_001" xlink:href="other_file.gml#BUILDING_001"/>
            <sibling/>
        </root>"#;

        let mut reader = quick_xml::NsReader::from_reader(std::io::Cursor::new(doc));
        let mut citygml_reader = CityGmlReader::new(ParseContext::default());
        let mut sr = citygml_reader
            .start_root(&mut reader)
            .expect("Failed to start root");

        // Capture the feature_id that <sibling/> sees.
        // A clean feature_stack gives None; corruption gives Some("BUILDING_001").
        let mut sibling_fid: Option<String> = None;
        let result = sr.parse_children(|child| {
            sibling_fid = child.extract_feature_id_and_type().0;
            Ok(())
        });

        // After the fix: an error is returned before <sibling/> is reached,
        // so the closure is never called and sibling_fid stays None.
        // Before the fix: Ok(()) is returned and sibling_fid = Some("BUILDING_001"),
        // proving the feature_stack was corrupted.
        assert!(
            result.is_err(),
            "parse succeeded but feature_stack was corrupted: \
             <sibling/> inherited stale feature_id={sibling_fid:?} \
             from the skipped cross-file href element"
        );
    }

    #[test]
    fn surface_prop_with_direct_composite_surface_stops_at_its_own_end_tag() {
        // `lodNSurface` is a gml:SurfacePropertyType: the surface is its direct child,
        // with no gml:surfaceMember wrapper. Shape taken from PLATEAU wtr data
        // (wtr:WaterClosureSurface/wtr:lod2Surface/gml:CompositeSurface).
        parse(
            r##"
            <root xmlns:gml="http://www.opengis.net/gml"
                  xmlns:wtr="http://www.opengis.net/citygml/waterbody/2.0">
                <wtr:lod2Surface>
                    <gml:CompositeSurface>
                        <gml:surfaceMember>
                            <gml:Polygon gml:id="poly1">
                                <gml:exterior>
                                    <gml:LinearRing>
                                        <gml:posList>0 0 0 1 0 0 1 1 0 0 0 0</gml:posList>
                                    </gml:LinearRing>
                                </gml:exterior>
                            </gml:Polygon>
                        </gml:surfaceMember>
                    </gml:CompositeSurface>
                </wtr:lod2Surface>
                <wtr:next/>
            </root>
        "##,
            |sr| {
                let mut geomrefs: GeometryRefs = Vec::new();
                let mut siblings = Vec::new();
                sr.parse_children(|child| match child.current_path().as_slice() {
                    b"wtr:lod2Surface" => {
                        child.parse_geometric_attr(&mut geomrefs, 2, GeometryParseType::Surface)
                    }
                    other => {
                        siblings.push(String::from_utf8_lossy(other).into_owned());
                        child.skip_current_element()
                    }
                })
                .expect("lod2Surface holding a CompositeSurface directly should parse");
                assert_eq!(siblings, ["wtr:next"]);
                assert_eq!(geomrefs.len(), 1);
                assert_eq!(geomrefs[0].len, 1);
            },
        );
    }

    #[test]
    fn surface_prop_with_other_direct_surfaces_stops_at_its_own_end_tag() {
        // Polygon, OrientableSurface (baseSurface by reference) and Surface, each as
        // the direct child of a surface property. The latter two are left with their
        // own end tag still open by their sub-parsers.
        parse(
            r##"
            <root xmlns:gml="http://www.opengis.net/gml"
                  xmlns:wtr="http://www.opengis.net/citygml/waterbody/2.0"
                  xmlns:xlink="http://www.w3.org/1999/xlink">
                <wtr:lod2Surface>
                    <gml:Polygon gml:id="poly1">
                        <gml:exterior>
                            <gml:LinearRing>
                                <gml:posList>0 0 0 1 0 0 1 1 0 0 0 0</gml:posList>
                            </gml:LinearRing>
                        </gml:exterior>
                    </gml:Polygon>
                </wtr:lod2Surface>
                <wtr:lod2Surface>
                    <gml:OrientableSurface orientation="-">
                        <gml:baseSurface xlink:href="#poly1"/>
                    </gml:OrientableSurface>
                </wtr:lod2Surface>
                <wtr:lod3Surface>
                    <gml:Surface>
                        <gml:patches>
                            <gml:PolygonPatch>
                                <gml:exterior>
                                    <gml:LinearRing>
                                        <gml:posList>0 0 0 1 0 0 1 1 0 0 0 0</gml:posList>
                                    </gml:LinearRing>
                                </gml:exterior>
                            </gml:PolygonPatch>
                        </gml:patches>
                    </gml:Surface>
                </wtr:lod3Surface>
                <wtr:next/>
            </root>
        "##,
            |sr| {
                let mut geomrefs: GeometryRefs = Vec::new();
                let mut siblings = Vec::new();
                sr.parse_children(|child| match child.current_path().as_slice() {
                    b"wtr:lod2Surface" => {
                        child.parse_geometric_attr(&mut geomrefs, 2, GeometryParseType::Surface)
                    }
                    b"wtr:lod3Surface" => {
                        child.parse_geometric_attr(&mut geomrefs, 3, GeometryParseType::Surface)
                    }
                    other => {
                        siblings.push(String::from_utf8_lossy(other).into_owned());
                        child.skip_current_element()
                    }
                })
                .expect("surface properties holding a surface directly should parse");
                assert_eq!(siblings, ["wtr:next"]);
                assert_eq!(geomrefs.len(), 3);
                // Polygon
                assert_eq!((geomrefs[0].lod, geomrefs[0].len), (2, 1));
                assert!(geomrefs[0].unresolved_refs.is_empty());
                // OrientableSurface: no polygon of its own, only the reference
                assert_eq!((geomrefs[1].lod, geomrefs[1].len), (2, 0));
                assert_eq!(geomrefs[1].unresolved_refs.len(), 1);
                assert!(geomrefs[1].unresolved_refs[0].2, "orientation=\"-\" flips");
                // Surface
                assert_eq!((geomrefs[2].lod, geomrefs[2].len), (3, 1));
                assert!(geomrefs[2].unresolved_refs.is_empty());
            },
        );
    }

    #[test]
    fn parse_tex_coord_list_drops_closing_uv() {
        // The second ring's last UV differs from its first one
        parse(
            r##"
            <app:TexCoordList xmlns:app="http://www.opengis.net/citygml/appearance/2.0">
                <app:textureCoordinates ring="#ring1">0 0 1 0 1 1 0 0</app:textureCoordinates>
                <app:textureCoordinates ring="#ring2">0 0 1 0 1 1 0.01 0</app:textureCoordinates>
            </app:TexCoordList>
        "##,
            |sr| {
                let mut tex_coords = TexCoordList::default();
                sr.parse_tex_coord_list(&mut tex_coords)
                    .expect("Should parse TexCoordList");
                assert_eq!(
                    tex_coords.coords_list,
                    vec![vec![0., 0., 1., 0., 1., 1.], vec![0., 0., 1., 0., 1., 1.]]
                );
            },
        );
    }
}
