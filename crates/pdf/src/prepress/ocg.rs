//! Optional content (PDF layers, s8.11): optional-content groups (OCGs),
//! the catalogue's `/OCProperties` default configuration, page
//! `/Properties` resources and marked-content wrapping.
//!
//! The catalogue keeps the OCG objects, the default configuration `/D`
//! with `/Order`, `/ON` and `/OFF` lists, and each page maps a resource
//! name to the OCG through `/Resources /Properties`. Content is wrapped
//! with `/<name> BDC ... EMC`.

use crate::error::{Error, Result};
use crate::model::{Document, Object, Value};

use super::{catalog_entries_mut, next_oid, put, set_page_resource};

/// Whether an optional-content group is visible when the document opens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OcgInitial {
    /// In the `/ON` list (the default).
    #[default]
    On,
    /// In the `/OFF` list: hidden until a viewer or action turns it on.
    Off,
}

/// One optional-content group (layer).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptionalContentGroup {
    /// `/Name` — the layer name shown in the viewer.
    pub name: String,
    /// Include the group in the `/View` usage application (screen).
    pub view: bool,
    /// Include the group in the `/Design` usage application (design and
    /// printing).
    pub print: bool,
    /// Whether the layer starts visible.
    pub initial: OcgInitial,
}

impl OptionalContentGroup {
    /// A group visible at open, for both viewing and design/printing.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            view: true,
            print: true,
            initial: OcgInitial::On,
        }
    }

    /// Set the usage application: view (screen) and/or design (print).
    pub fn with_intent(mut self, view: bool, print: bool) -> Self {
        self.view = view;
        self.print = print;
        self
    }

    /// Start hidden (`/OFF`).
    pub fn hidden(mut self) -> Self {
        self.initial = OcgInitial::Off;
        self
    }
}

fn intent_value(group: &OptionalContentGroup) -> Option<Value> {
    match (group.view, group.print) {
        // The default is both usage applications: no /Intent needed.
        (true, true) => None,
        (true, false) => Some(Value::name(b"View")),
        (false, true) => Some(Value::name(b"Design")),
        (false, false) => Some(Value::Array(vec![])),
    }
}

/// Add an optional-content group object and register it in the
/// catalogue's `/OCProperties` default configuration. Returns the OCG
/// object number.
///
/// Existing `/OCProperties` entries (other OCGs, their `/ON`/`/OFF`
/// lists and `/Order`) are kept; the new group is appended to each.
pub fn add_optional_content_group(
    document: &mut Document,
    group: &OptionalContentGroup,
) -> Result<i64> {
    let oid = next_oid(document);
    let mut entries = vec![
        (Value::name(b"Type"), Value::name(b"OCG")),
        (Value::name(b"Name"), Value::string(group.name.as_bytes())),
    ];
    if let Some(intent) = intent_value(group) {
        entries.push((Value::name(b"Intent"), intent));
    }
    document.insert(Object::indirect(Value::Dictionary(entries), oid, 0));
    let reference = Value::Reference { oid, gen: 0 };

    let catalog = catalog_entries_mut(document)?;
    let mut properties = catalog
        .iter()
        .find(|(key, _)| matches!(key, Value::Name(name) if name == b"OCProperties"))
        .and_then(|(_, value)| match value {
            Value::Dictionary(entries) => Some(entries.clone()),
            _ => None,
        })
        .unwrap_or_default();

    let mut groups = properties
        .iter()
        .find(|(key, _)| matches!(key, Value::Name(name) if name == b"OCGs"))
        .and_then(|(_, value)| match value {
            Value::Array(items) => Some(items.clone()),
            _ => None,
        })
        .unwrap_or_default();
    groups.push(reference.clone());

    let mut config = match properties
        .iter()
        .find(|(key, _)| matches!(key, Value::Name(name) if name == b"D"))
        .and_then(|(_, value)| match value {
            Value::Dictionary(entries) => Some(entries.clone()),
            _ => None,
        }) {
        Some(entries) => entries,
        None => vec![
            (Value::name(b"Name"), Value::string(group.name.as_bytes())),
            (Value::name(b"BaseState"), Value::name(b"ON")),
        ],
    };
    let append_reference = |entries: &mut Vec<(Value, Value)>, key: &[u8]| {
        let mut items = entries
            .iter()
            .find(|(entry_key, _)| matches!(entry_key, Value::Name(name) if name == key))
            .and_then(|(_, value)| match value {
                Value::Array(items) => Some(items.clone()),
                _ => None,
            })
            .unwrap_or_default();
        items.push(reference.clone());
        put(entries, key, Value::Array(items));
    };
    match group.initial {
        OcgInitial::On => {
            append_reference(&mut config, b"ON");
            // Keep an /OFF list if there is one, without this group.
            if let Some(index) = config
                .iter()
                .position(|(key, _)| matches!(key, Value::Name(name) if name == b"OFF"))
            {
                if let Value::Array(items) = &mut config[index].1 {
                    items.retain(|item| item != &reference);
                }
            }
        }
        OcgInitial::Off => {
            append_reference(&mut config, b"OFF");
            if let Some(index) = config
                .iter()
                .position(|(key, _)| matches!(key, Value::Name(name) if name == b"ON"))
            {
                if let Value::Array(items) = &mut config[index].1 {
                    items.retain(|item| item != &reference);
                }
            }
        }
    }
    append_reference(&mut config, b"Order");
    put(&mut properties, b"D", Value::Dictionary(config));
    put(&mut properties, b"OCGs", Value::Array(groups));
    put(catalog, b"OCProperties", Value::Dictionary(properties));
    Ok(oid)
}

/// Map the page resource name `resource_name` to the OCG `ocg_oid` in the
/// page's `/Resources /Properties` dictionary, so a content stream can
/// wrap content with `/<resource_name> BDC ... EMC`.
pub fn set_ocg_property(
    document: &mut Document,
    page_index: usize,
    resource_name: &[u8],
    ocg_oid: i64,
) -> Result<()> {
    if document.object(ocg_oid, 0).is_none() {
        return Err(Error::Validation {
            field_name: Some("OCG".into()),
            predicate_name: None,
            message: format!("object {ocg_oid} is not an optional-content group"),
        });
    }
    set_page_resource(
        document,
        page_index,
        b"Properties",
        resource_name,
        Value::Reference {
            oid: ocg_oid,
            gen: 0,
        },
    )
}

/// The marked-content begin operator for the page resource name
/// `resource_name`: `/<name> BDC`.
pub fn ocg_marked_content_begin(resource_name: &str) -> String {
    format!("/{resource_name} BDC\n")
}

/// The marked-content end operator.
pub fn ocg_marked_content_end() -> &'static str {
    "EMC\n"
}

/// Wrap `content` in the optional-content group named by the page
/// resource `resource_name`.
pub fn wrap_ocg_content(resource_name: &str, content: &[u8]) -> Vec<u8> {
    let mut out = ocg_marked_content_begin(resource_name).into_bytes();
    out.extend_from_slice(content);
    if !content.ends_with(b"\n") {
        out.push(b'\n');
    }
    out.extend_from_slice(ocg_marked_content_end().as_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Document;

    fn document_with_page() -> Document {
        let mut document = Document::default();
        document.insert(Object::indirect(
            Value::Dictionary(vec![
                (Value::name(b"Type"), Value::name(b"Catalog")),
                (Value::name(b"Pages"), Value::Reference { oid: 2, gen: 0 }),
            ]),
            1,
            0,
        ));
        document.insert(Object::indirect(
            Value::Dictionary(vec![
                (Value::name(b"Type"), Value::name(b"Pages")),
                (
                    Value::name(b"Kids"),
                    Value::Array(vec![Value::Reference { oid: 3, gen: 0 }]),
                ),
                (Value::name(b"Count"), Value::Integer(1)),
            ]),
            2,
            0,
        ));
        document.insert(Object::indirect(
            Value::Dictionary(vec![
                (Value::name(b"Type"), Value::name(b"Page")),
                (Value::name(b"Parent"), Value::Reference { oid: 2, gen: 0 }),
                (
                    Value::name(b"MediaBox"),
                    Value::Array(vec![
                        Value::Integer(0),
                        Value::Integer(0),
                        Value::Integer(100),
                        Value::Integer(100),
                    ]),
                ),
            ]),
            3,
            0,
        ));
        document.trailer = Some(Value::Dictionary(vec![(
            Value::name(b"Root"),
            Value::Reference { oid: 1, gen: 0 },
        )]));
        document
    }

    fn refs(items: Option<&Value>) -> Vec<i64> {
        match items {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|item| match item {
                    Value::Reference { oid, .. } => Some(*oid),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    #[test]
    fn adding_groups_builds_the_default_configuration() {
        let mut document = document_with_page();
        let visible =
            add_optional_content_group(&mut document, &OptionalContentGroup::new("Visible"))
                .unwrap();
        let hidden = add_optional_content_group(
            &mut document,
            &OptionalContentGroup::new("Hidden")
                .hidden()
                .with_intent(false, true),
        )
        .unwrap();

        let catalog = document.catalog().unwrap();
        let properties = catalog.get(b"OCProperties").unwrap();
        assert_eq!(refs(properties.get(b"OCGs")), vec![visible, hidden]);
        let config = properties.get(b"D").unwrap();
        assert_eq!(config.get(b"BaseState"), Some(&Value::name(b"ON")));
        assert_eq!(refs(config.get(b"ON")), vec![visible]);
        assert_eq!(refs(config.get(b"OFF")), vec![hidden]);
        assert_eq!(refs(config.get(b"Order")), vec![visible, hidden]);

        let first = document.object(visible, 0).unwrap().value.clone();
        assert_eq!(first.get(b"Type"), Some(&Value::name(b"OCG")));
        assert_eq!(first.get(b"Name"), Some(&Value::string(b"Visible")));
        assert!(first.get(b"Intent").is_none(), "both intents need no entry");
        let second = document.object(hidden, 0).unwrap().value.clone();
        assert_eq!(second.get(b"Intent"), Some(&Value::name(b"Design")));
    }

    #[test]
    fn view_only_intent_is_written_as_view() {
        let mut document = document_with_page();
        let oid = add_optional_content_group(
            &mut document,
            &OptionalContentGroup::new("Screen").with_intent(true, false),
        )
        .unwrap();
        assert_eq!(
            document.object(oid, 0).unwrap().value.get(b"Intent"),
            Some(&Value::name(b"View"))
        );
    }

    #[test]
    fn the_ocg_property_is_a_page_resource() {
        let mut document = document_with_page();
        let oid =
            add_optional_content_group(&mut document, &OptionalContentGroup::new("Layer")).unwrap();
        set_ocg_property(&mut document, 0, b"OC1", oid).unwrap();
        let page = document.page(0).unwrap();
        assert_eq!(
            page.resource(b"Properties", b"OC1"),
            Some(&Value::Dictionary(vec![
                (Value::name(b"Type"), Value::name(b"OCG")),
                (Value::name(b"Name"), Value::string(b"Layer")),
            ]))
        );
        assert!(set_ocg_property(&mut document, 0, b"OC1", 999).is_err());
    }

    #[test]
    fn content_is_wrapped_in_marked_content_operators() {
        assert_eq!(ocg_marked_content_begin("OC1"), "/OC1 BDC\n");
        assert_eq!(ocg_marked_content_end(), "EMC\n");
        assert_eq!(
            String::from_utf8(wrap_ocg_content("OC1", b"0 0 m 10 10 l S")).unwrap(),
            "/OC1 BDC\n0 0 m 10 10 l S\nEMC\n"
        );
    }

    #[test]
    fn groups_survive_a_write_and_parse_round_trip() {
        let mut document = document_with_page();
        let visible =
            add_optional_content_group(&mut document, &OptionalContentGroup::new("Visible"))
                .unwrap();
        let hidden = add_optional_content_group(
            &mut document,
            &OptionalContentGroup::new("Hidden").hidden(),
        )
        .unwrap();
        set_ocg_property(&mut document, 0, b"OC1", hidden).unwrap();
        let bytes = crate::writer::write(&document).unwrap();
        let reparsed = crate::parse(&bytes).unwrap();
        let catalog = reparsed.catalog().unwrap();
        let properties = catalog.get(b"OCProperties").unwrap();
        assert_eq!(refs(properties.get(b"OCGs")), vec![visible, hidden]);
        let config = properties.get(b"D").unwrap();
        assert_eq!(refs(config.get(b"OFF")), vec![hidden]);
        assert_eq!(refs(config.get(b"ON")), vec![visible]);
    }
}
