//! Embedded files and PDF/A-4f /AF attachment lists.
//!
//! [`add_attachments`] writes one `/EmbeddedFile` stream and `/Filespec`
//! per [`EmbeddedFileDescriptor`], appends the file specifications to the
//! catalogue's `/Names` → `/EmbeddedFiles` name tree (sorted by filename),
//! and adds the same references to the catalogue's `/AF` array with each
//! file specification carrying `/AFRelationship`. Existing attachments are
//! preserved; a descriptor with the same filename replaces the previous
//! entry in the name tree and `/AF` array.
//!
//! The PDF writer itself does not invent attachments: a PDF/A-4f file
//! needs at least one real embedded file, added through this module before
//! calling [`crate::writer::write_conforming`].

use std::collections::BTreeMap;

use crate::error::{Error, Result};
use crate::model::{Document, Object, Value};
use crate::prepress::{catalog_entries_mut, next_oid};

/// Relationship of an embedded file to the PDF document
/// (PDF 2.0 / PDF/A-4f /AFRelationship values).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfRelationship {
    Source,
    Data,
    Alternative,
    Supplement,
    EncryptedPackage,
    Metadata,
    Unspecified,
}

impl AfRelationship {
    /// The PDF name used for the value.
    pub fn name(self) -> &'static [u8] {
        match self {
            Self::Source => b"Source",
            Self::Data => b"Data",
            Self::Alternative => b"Alternative",
            Self::Supplement => b"Supplement",
            Self::EncryptedPackage => b"EncryptedPackage",
            Self::Metadata => b"Metadata",
            Self::Unspecified => b"Unspecified",
        }
    }
}

/// One file to embed in a PDF document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddedFileDescriptor {
    /// Visible filename (`/F` and `/UF`, and the `/Names` key).
    pub filename: String,
    /// Raw file bytes.
    pub bytes: Vec<u8>,
    /// MIME type (`text/plain`, `application/pdf`, ...); written as the
    /// `/EmbeddedFile` stream `/Subtype` name.
    pub mime_type: String,
    /// Relationship of the file to the document (`/AFRelationship`).
    pub af_relationship: AfRelationship,
    /// Optional description (`/Desc`).
    pub description: Option<String>,
    /// Optional PDF date string for the embedded file `/Params` (for
    /// example `D:20270101000000Z`).
    pub creation_date: Option<String>,
    /// Optional PDF date string for the embedded file `/Params`.
    pub modification_date: Option<String>,
}

impl EmbeddedFileDescriptor {
    /// A descriptor with empty optional fields and
    /// [`AfRelationship::Unspecified`].
    pub fn new(
        filename: impl Into<String>,
        bytes: impl Into<Vec<u8>>,
        mime_type: impl Into<String>,
    ) -> Self {
        Self {
            filename: filename.into(),
            bytes: bytes.into(),
            mime_type: mime_type.into(),
            af_relationship: AfRelationship::Unspecified,
            description: None,
            creation_date: None,
            modification_date: None,
        }
    }

    /// Set the `/AFRelationship`.
    pub fn with_af_relationship(mut self, relationship: AfRelationship) -> Self {
        self.af_relationship = relationship;
        self
    }

    /// Set `/Desc`.
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set the embedded file `/Params/CreationDate`.
    pub fn with_creation_date(mut self, date: impl Into<String>) -> Self {
        self.creation_date = Some(date.into());
        self
    }

    /// Set the embedded file `/Params/ModDate`.
    pub fn with_modification_date(mut self, date: impl Into<String>) -> Self {
        self.modification_date = Some(date.into());
        self
    }
}

/// Embed `descriptors` in `document`.
///
/// Writes `/EmbeddedFile` streams and `/Filespec` dictionaries, updates
/// the catalogue `/Names` → `/EmbeddedFiles` name tree (sorted by
/// filename) and the `/AF` array, and returns the file specification
/// object numbers in input order.
pub fn add_attachments(
    document: &mut Document,
    descriptors: &[EmbeddedFileDescriptor],
) -> Result<Vec<i64>> {
    for descriptor in descriptors {
        validate_descriptor(descriptor)?;
    }

    let mut returned = Vec::with_capacity(descriptors.len());
    let mut new_specs = Vec::with_capacity(descriptors.len());
    let mut descriptor_by_name: BTreeMap<String, i64> = BTreeMap::new();

    for descriptor in descriptors {
        if descriptor_by_name.contains_key(&descriptor.filename) {
            return Err(Error::Validation {
                field_name: Some("EmbeddedFileDescriptor.filename".into()),
                predicate_name: None,
                message: format!(
                    "duplicate embedded filename {:?} in one add_attachments call",
                    descriptor.filename
                ),
            });
        }

        let stream_oid = next_oid(document);
        let spec_oid = stream_oid + 1;

        let mut stream_dict = vec![
            (Value::name(b"Type"), Value::name(b"EmbeddedFile")),
            (
                Value::name(b"Subtype"),
                Value::name(descriptor.mime_type.as_bytes().to_vec()),
            ),
        ];
        let mut params = vec![(
            Value::name(b"Size"),
            Value::Integer(descriptor.bytes.len() as i64),
        )];
        if let Some(date) = &descriptor.creation_date {
            params.push((Value::name(b"CreationDate"), Value::string(date.as_bytes())));
        }
        if let Some(date) = &descriptor.modification_date {
            params.push((Value::name(b"ModDate"), Value::string(date.as_bytes())));
        }
        stream_dict.push((Value::name(b"Params"), Value::Dictionary(params)));

        document.insert(Object::indirect(
            Value::Stream {
                dict: stream_dict,
                bytes: descriptor.bytes.clone(),
            },
            stream_oid,
            0,
        ));

        let mut filespec = vec![
            (Value::name(b"Type"), Value::name(b"Filespec")),
            (
                Value::name(b"F"),
                Value::string(descriptor.filename.as_bytes()),
            ),
            (
                Value::name(b"UF"),
                Value::string(descriptor.filename.as_bytes()),
            ),
        ];
        if let Some(description) = &descriptor.description {
            filespec.push((Value::name(b"Desc"), Value::string(description.as_bytes())));
        }
        filespec.push((
            Value::name(b"AFRelationship"),
            Value::name(descriptor.af_relationship.name().to_vec()),
        ));
        filespec.push((
            Value::name(b"EF"),
            Value::Dictionary(vec![
                (
                    Value::name(b"F"),
                    Value::Reference {
                        oid: stream_oid,
                        gen: 0,
                    },
                ),
                (
                    Value::name(b"UF"),
                    Value::Reference {
                        oid: stream_oid,
                        gen: 0,
                    },
                ),
            ]),
        ));

        document.insert(Object::indirect(Value::Dictionary(filespec), spec_oid, 0));
        returned.push(spec_oid);
        descriptor_by_name.insert(descriptor.filename.clone(), spec_oid);
        new_specs.push((descriptor.filename.clone(), spec_oid));
    }

    // Existing name-tree entries (object number by filename) and existing
    // /AF references, so add_attachments appends instead of replacing.
    let (mut existing_names, mut existing_af) = existing_attachment_state(document)?;
    for (name, spec_oid) in &new_specs {
        existing_names.insert(name.clone(), *spec_oid);
    }

    // "A descriptor with the same filename replaces the previous entry":
    // drop old /AF references that are no longer in the name tree.
    let live: std::collections::BTreeSet<i64> = existing_names.values().copied().collect();
    existing_af.retain(|oid| live.contains(oid));
    for (_, spec_oid) in &new_specs {
        if !existing_af.contains(spec_oid) {
            existing_af.push(*spec_oid);
        }
    }

    // /Names -> /EmbeddedFiles -> << /Names [name ref ...] >>, sorted.
    let mut names_array = Vec::with_capacity(existing_names.len() * 2);
    for (name, spec_oid) in existing_names {
        names_array.push(Value::string(name.as_bytes()));
        names_array.push(Value::Reference {
            oid: spec_oid,
            gen: 0,
        });
    }
    let embedded_files =
        Value::Dictionary(vec![(Value::name(b"Names"), Value::Array(names_array))]);

    let existing_names_value = document
        .catalog()
        .and_then(|catalog| catalog.get(b"Names"))
        .cloned();
    let mut names_entries = match existing_names_value {
        Some(Value::Dictionary(entries)) => entries,
        Some(Value::Reference { oid, gen }) => match document.object(oid, gen).map(|o| &o.value) {
            Some(Value::Dictionary(entries)) => entries.clone(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    set_catalog_entry(&mut names_entries, b"EmbeddedFiles", embedded_files);
    let catalog = catalog_entries_mut(document)?;
    set_catalog_entry(catalog, b"Names", Value::Dictionary(names_entries));
    set_catalog_entry(
        catalog,
        b"AF",
        Value::Array(
            existing_af
                .into_iter()
                .map(|oid| Value::Reference { oid, gen: 0 })
                .collect(),
        ),
    );

    Ok(returned)
}

fn validate_descriptor(descriptor: &EmbeddedFileDescriptor) -> Result<()> {
    if descriptor.filename.is_empty() {
        return Err(Error::Validation {
            field_name: Some("EmbeddedFileDescriptor.filename".into()),
            predicate_name: None,
            message: "embedded filename must not be empty".into(),
        });
    }
    if descriptor.filename.contains('\0') {
        return Err(Error::Validation {
            field_name: Some("EmbeddedFileDescriptor.filename".into()),
            predicate_name: None,
            message: "embedded filename must not contain NUL".into(),
        });
    }
    if descriptor.mime_type.is_empty() || descriptor.mime_type.contains('\0') {
        return Err(Error::Validation {
            field_name: Some("EmbeddedFileDescriptor.mime_type".into()),
            predicate_name: None,
            message: format!(
                "embedded MIME type {:?} is not a valid PDF name",
                descriptor.mime_type
            ),
        });
    }
    for (field, value) in [
        ("creation_date", descriptor.creation_date.as_deref()),
        ("modification_date", descriptor.modification_date.as_deref()),
    ] {
        if let Some(value) = value {
            if value.is_empty() || value.contains('\0') {
                return Err(Error::Validation {
                    field_name: Some(format!("EmbeddedFileDescriptor.{field}")),
                    predicate_name: None,
                    message: format!("{field} must be a non-empty PDF date string"),
                });
            }
        }
    }
    Ok(())
}

/// Collect the existing `/Names/EmbeddedFiles` entries and `/AF`
/// references (by object number, in order).
fn existing_attachment_state(document: &Document) -> Result<(BTreeMap<String, i64>, Vec<i64>)> {
    let Some(catalog) = document.catalog() else {
        return Err(Error::Serialize {
            message: "the document has no catalog".into(),
        });
    };

    let mut names = BTreeMap::new();
    if let Some(names_dict) = resolve_dict(document, catalog.get(b"Names"), 0)? {
        if let Some(embedded) = resolve_dict(document, names_dict.get(b"EmbeddedFiles"), 0)? {
            if let Some(Value::Array(items)) = embedded.get(b"Names") {
                let mut index = 0usize;
                while let Some(key) = items.get(index) {
                    let Some(Value::Reference { oid, .. }) = items.get(index + 1) else {
                        break;
                    };
                    let Some(key_bytes) = key.as_bytes() else {
                        break;
                    };
                    names.insert(String::from_utf8_lossy(key_bytes).into_owned(), *oid);
                    index += 2;
                }
            }
        }
    }

    let mut af = Vec::new();
    if let Some(Value::Array(items)) = catalog.get(b"AF") {
        for item in items {
            if let Value::Reference { oid, .. } = item {
                if !af.contains(oid) {
                    af.push(*oid);
                }
            }
        }
    }

    Ok((names, af))
}

/// Resolve a value that may be a direct dictionary or a reference to one.
fn resolve_dict<'a>(
    document: &'a Document,
    value: Option<&'a Value>,
    depth: usize,
) -> Result<Option<&'a Value>> {
    if depth > 4 {
        return Ok(None);
    }
    match value {
        Some(Value::Dictionary(_)) => Ok(value),
        Some(Value::Reference { oid, gen }) => {
            let Some(object) = document.object(*oid, *gen) else {
                return Ok(None);
            };
            match &object.value {
                Value::Dictionary(_) => Ok(Some(&object.value)),
                Value::Reference { .. } => resolve_dict(document, Some(&object.value), depth + 1),
                _ => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

/// Replace or insert `key` in a dictionary.
fn set_catalog_entry(entries: &mut Vec<(Value, Value)>, key: &[u8], value: Value) {
    if let Some(slot) = entries
        .iter_mut()
        .find(|(existing, _)| matches!(existing, Value::Name(name) if name == key))
    {
        slot.1 = value;
    } else {
        entries.push((Value::name(key.to_vec()), value));
    }
}
