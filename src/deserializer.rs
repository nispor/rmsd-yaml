// SPDX-License-Identifier: Apache-2.0

// Code here is based on example code in
//      https://serde.rs/impl-serializer.html
//      (https://github.com/serde-rs/serde-rs.github.io)
// which is licensed under CC-BY-SA-4.0 license

use std::{io::Read, str::FromStr};

use serde::{
    Deserialize, Serialize,
    de::{Deserializer, Expected, Visitor},
};

use crate::{
    Error, ErrorKind, MappingAccess, SequenceAccess, Value, ValueData,
    ValueEnumAccess, YamlPosition, YamlScalarStyle, YamlTag,
    compose::MAX_COMPOSED_NODES, parser::MAX_NESTING_DEPTH,
};

/// Options controlling the resource limits enforced while parsing
/// YAML, guarding against maliciously crafted input (deeply nested
/// documents, anchor/alias expansion bombs) exhausting the stack or
/// memory. Used by the `_with_opt` variants of [`from_str`] and
/// [`from_reader`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct YamlParseOption {
    /// Maximum node nesting depth (block or flow, sequences and
    /// mappings). Default is 128.
    pub max_depth: usize,
    /// Maximum number of `Value` nodes a single document may realize
    /// during composition, including nodes duplicated by resolving an
    /// alias and the copies retained in the anchor table. Default is
    /// 100,000.
    pub max_nodes: usize,
    /// Maximum number of bytes [`from_reader_with_opt`] will read from
    /// the stream in total before giving up with
    /// `ErrorKind::InputTooLarge`, or
    /// `0` for no limit. Default is 0 (no limit, matching
    /// `from_reader`'s historical behavior). Has no effect on
    /// [`from_str_with_opt`], whose input is already fully in memory
    /// by the time it receives it; set this instead of wrapping the
    /// reader in `Read::take` yourself when reading from an
    /// untrusted, size-unbounded source (e.g. a network socket).
    pub max_input_bytes: usize,
}

impl Default for YamlParseOption {
    fn default() -> Self {
        Self {
            max_depth: MAX_NESTING_DEPTH,
            max_nodes: MAX_COMPOSED_NODES,
            max_input_bytes: 0,
        }
    }
}

#[derive(Debug, Default)]
pub struct YamlDeserializer {
    pub(crate) parsed: Value,
    // Path of the value currently being deserialized, e.g.
    // `config[0].cwnd`, used to prefix type-mismatch error messages
    // like serde_yaml (`cwnd: invalid type: integer `-20`, expected u32`).
    pub(crate) path: String,
}

impl YamlDeserializer {
    /// Build a `serde_yaml`-style `invalid type` error message
    /// (`invalid type: {actual}, expected {expected}`) for the value
    /// currently being deserialized, keeping the original error kind
    /// (e.g. `NumberOverflow`).
    fn invalid_type_error<'de, V>(&self, kind: ErrorKind, visitor: &V) -> Error
    where
        V: Visitor<'de>,
    {
        let actual = self.parsed.unexpected();
        let expected: &dyn Expected = visitor;
        let msg = format!("invalid type: {actual}, expected {expected}");
        Error::new(kind, msg, self.parsed.start, self.parsed.end)
    }

    fn deserialize_any_inner<'de, V>(
        &mut self,
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        if matches!(self.parsed.data, ValueData::Tag(_)) {
            // Consume the tagged node: no `Value` clone is needed.
            let parsed = std::mem::take(&mut self.parsed);
            return visitor.visit_enum(ValueEnumAccess::new(parsed));
        }
        match &self.parsed.data {
            ValueData::Null => self.deserialize_unit(visitor),
            ValueData::String(_) => {
                if self.parsed.is_null() {
                    self.deserialize_unit(visitor)
                } else if self.parsed.is_bool() {
                    self.deserialize_bool(visitor)
                } else if self.parsed.is_integer() {
                    self.deserialize_u64(visitor)
                } else if self.parsed.is_signed_integer() {
                    self.deserialize_i64(visitor)
                } else if self.parsed.is_float() {
                    self.deserialize_f64(visitor)
                } else {
                    self.deserialize_str(visitor)
                }
            }
            ValueData::Array(_) => self.deserialize_seq(visitor),
            ValueData::Map(_) => self.deserialize_map(visitor),
            // Deliver the resolved tag through serde's enum mechanism,
            // like `serde_yaml`. Visitors that understand enums
            // (`Value`, Rust enums) receive the tag; generic "any"
            // visitors without `visit_enum` reject tagged nodes
            // instead of resolving them transparently.
            ValueData::Tag(_) => unreachable!("tag handled above"),
        }
    }

    fn tagged_inner(&self) -> Result<YamlDeserializer, Error> {
        let ValueData::Tag(tag) = &self.parsed.data else {
            return Err(Error::new(
                ErrorKind::Bug,
                "tagged_inner() called on an untagged node".to_string(),
                self.parsed.start,
                self.parsed.end,
            ));
        };
        let mut inner = YamlDeserializer {
            parsed: Value {
                data: tag.data.clone(),
                start: self.parsed.start,
                end: self.parsed.end,
                meta: self.parsed.meta.clone(),
            },
            path: self.path.clone(),
        };
        match tag.name.as_str() {
            "<tag:yaml.org,2002:str>" | "<!>" => {
                inner.parsed.meta.scalar_style =
                    Some(YamlScalarStyle::SingleQuoted);
            }
            "<tag:yaml.org,2002:int>"
            | "<tag:yaml.org,2002:float>"
            | "<tag:yaml.org,2002:bool>"
            | "<tag:yaml.org,2002:null>" => {
                inner.parsed.meta.scalar_style = Some(YamlScalarStyle::Plain);
            }
            _ => {}
        }
        Ok(inner)
    }
}

pub fn from_str<'a, T>(s: &'a str) -> Result<T, Error>
where
    T: Deserialize<'a>,
{
    from_str_with_opt(s, YamlParseOption::default())
}

/// Like [`from_str`], but with configurable resource limits instead of
/// the defaults:
///
/// ```
/// use rmsd_yaml::{YamlParseOption, from_str_with_opt};
///
/// let mut option = YamlParseOption::default();
/// option.max_depth = 4;
/// let err =
///     from_str_with_opt::<rmsd_yaml::Value>("[[[[[1]]]]]", option)
///         .unwrap_err();
/// assert_eq!(err.kind(), rmsd_yaml::ErrorKind::RecursionLimitExceeded);
/// ```
pub fn from_str_with_opt<'a, T>(
    s: &'a str,
    option: YamlParseOption,
) -> Result<T, Error>
where
    T: Deserialize<'a>,
{
    let mut stream = crate::BorrowedDeserializer::from_str_with_opt(s, option)?;
    let Some(document) = stream.next_document()? else {
        return T::deserialize(&mut YamlDeserializer {
            parsed: Value::default(),
            path: String::new(),
        });
    };
    let value = T::deserialize(document)?;
    let (has_second, second_error) = stream.skip_next_document()?;
    if has_second {
        if let Some(error) = second_error {
            return Err(error);
        }
        return Err(Error::new(
            ErrorKind::NoSupportMultipleDocuments,
            "No support of multiple YAML documents".to_string(),
            YamlPosition::default(),
            YamlPosition::default(),
        ));
    }
    Ok(value)
}

/// Interpret a [`Value`] as an instance of type `T`, mirroring
/// `serde_yaml::from_value`.
pub fn from_value<T>(value: Value) -> Result<T, Error>
where
    T: serde::de::DeserializeOwned,
{
    let mut deserializer = YamlDeserializer {
        parsed: value,
        path: String::new(),
    };
    T::deserialize(&mut deserializer)
}

/// Serialize a value into a [`Value`] tree, mirroring `serde_yaml::to_value`.
///
/// The value is first serialized to YAML text and then composed back into a
/// [`Value`] tree, so the result carries round-trip metadata just like a
/// parsed document.
pub fn to_value<T>(value: T) -> Result<Value, Error>
where
    T: Serialize,
{
    let yaml = crate::to_string(&value)?;
    Value::from_str(&yaml)
}

/// Deserialize an instance of type `T` from an I/O stream of YAML.
///
/// Mirrors `serde_yaml::from_reader`. Input is read incrementally and
/// only the current document is retained. There is no size limit by
/// default: when reading from an untrusted, size-unbounded source
/// (e.g. a network socket), either wrap `rdr` in
/// [`Read::take`](std::io::Read::take) yourself, or use
/// [`from_reader_with_opt`] with `YamlParseOption::max_input_bytes`
/// set.
pub fn from_reader<R, T>(rdr: R) -> Result<T, Error>
where
    R: std::io::Read,
    T: serde::de::DeserializeOwned,
{
    from_reader_with_opt(rdr, YamlParseOption::default())
}

/// Like [`from_reader`], but with configurable resource limits instead
/// of the defaults:
///
/// ```
/// use rmsd_yaml::{YamlParseOption, from_reader_with_opt};
///
/// let mut option = YamlParseOption::default();
/// option.max_input_bytes = 8;
/// let err = from_reader_with_opt::<_, String>(
///     "this input is over 8 bytes long".as_bytes(),
///     option,
/// )
/// .unwrap_err();
/// assert_eq!(err.kind(), rmsd_yaml::ErrorKind::InputTooLarge);
/// ```
pub fn from_reader_with_opt<R, T>(
    rdr: R,
    option: YamlParseOption,
) -> Result<T, Error>
where
    R: std::io::Read,
    T: serde::de::DeserializeOwned,
{
    let mut stream =
        crate::ReaderDeserializer::from_reader_with_opt(rdr, option)?;
    let Some(document) = stream.next_document()? else {
        return T::deserialize(&mut YamlDeserializer {
            parsed: Value::default(),
            path: String::new(),
        });
    };
    let value = T::deserialize(document)?;
    if stream.next_document()?.is_some() {
        return Err(Error::new(
            ErrorKind::NoSupportMultipleDocuments,
            "No support of multiple YAML documents".to_string(),
            YamlPosition::default(),
            YamlPosition::default(),
        ));
    }
    Ok(value)
}

/// Read `rdr` to a `String`, capped at `max_input_bytes` (or
/// unbounded when it is `0`). Reads one byte past the limit so a
/// stream containing exactly `max_input_bytes` can be told apart from
/// one that exceeds it, instead of silently truncating.
pub(crate) fn read_to_string_with_limit(
    rdr: &mut impl std::io::Read,
    max_input_bytes: usize,
) -> Result<String, Error> {
    let mut content = Vec::new();
    if max_input_bytes == 0 {
        rdr.read_to_end(&mut content)?;
    } else {
        let take_limit = (max_input_bytes as u64).saturating_add(1);
        rdr.take(take_limit).read_to_end(&mut content)?;
        if content.len() > max_input_bytes {
            return Err(Error::new(
                ErrorKind::InputTooLarge,
                format!(
                    "YAML input exceeds the maximum supported size of \
                     {max_input_bytes} bytes"
                ),
                YamlPosition::EOF,
                YamlPosition::EOF,
            ));
        }
    }
    String::from_utf8(content).map_err(|_| {
        Error::new(
            ErrorKind::InvalidUtf8,
            "stream did not contain valid UTF-8".to_string(),
            YamlPosition::EOF,
            YamlPosition::EOF,
        )
    })
}

impl<'de> Deserializer<'de> for &mut YamlDeserializer {
    type Error = Error;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_any_inner(visitor)
    }

    fn deserialize_bool<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // Resolve a YAML tag (e.g. `!!bool "true"`) before type
        // coercion; tag-driven type forcing is only performed in
        // `deserialize_any`, so a concrete-boolean target would
        // otherwise see a raw `ValueData::Tag` and be rejected.
        if matches!(self.parsed.data, ValueData::Tag(_)) {
            return self.tagged_inner()?.deserialize_bool(visitor);
        }
        match self.parsed.as_bool() {
            Ok(v) => visitor.visit_bool(v),
            Err(e) => Err(self.invalid_type_error(e.kind(), &visitor)),
        }
    }

    fn deserialize_i8<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // Resolve a YAML tag before coercion (see deserialize_bool).
        if matches!(self.parsed.data, ValueData::Tag(_)) {
            return self.tagged_inner()?.deserialize_i8(visitor);
        }
        match self.parsed.as_i8() {
            Ok(v) => visitor.visit_i8(v),
            Err(e) => Err(self.invalid_type_error(e.kind(), &visitor)),
        }
    }

    fn deserialize_i16<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // Resolve a YAML tag before coercion (see deserialize_bool).
        if matches!(self.parsed.data, ValueData::Tag(_)) {
            return self.tagged_inner()?.deserialize_i16(visitor);
        }
        match self.parsed.as_i16() {
            Ok(v) => visitor.visit_i16(v),
            Err(e) => Err(self.invalid_type_error(e.kind(), &visitor)),
        }
    }

    fn deserialize_i32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // Resolve a YAML tag before coercion (see deserialize_bool).
        if matches!(self.parsed.data, ValueData::Tag(_)) {
            return self.tagged_inner()?.deserialize_i32(visitor);
        }
        match self.parsed.as_i32() {
            Ok(v) => visitor.visit_i32(v),
            Err(e) => Err(self.invalid_type_error(e.kind(), &visitor)),
        }
    }

    fn deserialize_i64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // Resolve a YAML tag before coercion (see deserialize_bool).
        if matches!(self.parsed.data, ValueData::Tag(_)) {
            return self.tagged_inner()?.deserialize_i64(visitor);
        }
        match self.parsed.as_i64() {
            Ok(v) => visitor.visit_i64(v),
            Err(e) => Err(self.invalid_type_error(e.kind(), &visitor)),
        }
    }

    fn deserialize_u8<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // Resolve a YAML tag before coercion (see deserialize_bool).
        if matches!(self.parsed.data, ValueData::Tag(_)) {
            return self.tagged_inner()?.deserialize_u8(visitor);
        }
        match self.parsed.as_u8() {
            Ok(v) => visitor.visit_u8(v),
            Err(e) => Err(self.invalid_type_error(e.kind(), &visitor)),
        }
    }

    fn deserialize_u16<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // Resolve a YAML tag before coercion (see deserialize_bool).
        if matches!(self.parsed.data, ValueData::Tag(_)) {
            return self.tagged_inner()?.deserialize_u16(visitor);
        }
        match self.parsed.as_u16() {
            Ok(v) => visitor.visit_u16(v),
            Err(e) => Err(self.invalid_type_error(e.kind(), &visitor)),
        }
    }

    fn deserialize_u32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // Resolve a YAML tag before coercion (see deserialize_bool).
        if matches!(self.parsed.data, ValueData::Tag(_)) {
            return self.tagged_inner()?.deserialize_u32(visitor);
        }
        match self.parsed.as_u32() {
            Ok(v) => visitor.visit_u32(v),
            Err(e) => Err(self.invalid_type_error(e.kind(), &visitor)),
        }
    }

    fn deserialize_u64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // Resolve a YAML tag before coercion (see deserialize_bool).
        if matches!(self.parsed.data, ValueData::Tag(_)) {
            return self.tagged_inner()?.deserialize_u64(visitor);
        }
        match self.parsed.as_u64() {
            Ok(v) => visitor.visit_u64(v),
            Err(e) => Err(self.invalid_type_error(e.kind(), &visitor)),
        }
    }

    fn deserialize_f32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_f64(visitor)
    }

    fn deserialize_f64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // Resolve a YAML tag before coercion (see deserialize_bool).
        if matches!(self.parsed.data, ValueData::Tag(_)) {
            return self.tagged_inner()?.deserialize_f64(visitor);
        }
        match self.parsed.as_f64() {
            Ok(v) => visitor.visit_f64(v),
            Err(e) => Err(self.invalid_type_error(e.kind(), &visitor)),
        }
    }

    fn deserialize_char<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // Resolve a YAML tag before coercion (see deserialize_bool).
        if matches!(self.parsed.data, ValueData::Tag(_)) {
            return self.tagged_inner()?.deserialize_char(visitor);
        }
        visitor.visit_char(self.parsed.as_char()?)
    }

    fn deserialize_str<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_str(self.parsed.as_str()?)
    }

    fn deserialize_string<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_string(self.parsed.as_str()?.to_string())
    }

    fn deserialize_bytes<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_byte_buf(visitor)
    }

    fn deserialize_byte_buf<V>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // Only `!!binary` tagged scalars carry binary data; plain
        // scalars and other tags are rejected like serde_yaml.
        if let ValueData::Tag(tag) = &self.parsed.data
            && tag.name == "<tag:yaml.org,2002:binary>"
            && let ValueData::String(s) = &tag.data
        {
            let bytes = crate::base64::decode(s).map_err(|e| {
                Error::new(
                    ErrorKind::InvalidNumber,
                    format!("Invalid base64 in !!binary tag: {e}"),
                    self.parsed.start,
                    self.parsed.end,
                )
            })?;
            return visitor.visit_byte_buf(bytes);
        }
        Err(Error::new(
            ErrorKind::BytesUnsupported,
            "Deserializing bytes is not supported (expected !!binary tag)"
                .to_string(),
            self.parsed.start,
            self.parsed.end,
        ))
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        if self.parsed.is_null() {
            visitor.visit_none()
        } else {
            visitor.visit_some(self)
        }
    }

    fn deserialize_unit<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        if self.parsed.is_null() {
            visitor.visit_unit()
        } else {
            Err(Error::new(
                ErrorKind::UnexpectedYamlNodeType,
                format!("Expecting null, but got {}", self.parsed.data),
                self.parsed.start,
                self.parsed.end,
            ))
        }
    }

    fn deserialize_unit_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_unit(visitor)
    }

    fn deserialize_newtype_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let start = self.parsed.start;
        let end = self.parsed.end;
        let null = self.parsed.is_null();
        let parsed = std::mem::take(&mut self.parsed);
        let data = match parsed.data {
            ValueData::Array(v) => v,
            ValueData::Tag(tag) => match tag.data {
                ValueData::Array(v) => v,
                other => {
                    let got = ValueData::Tag(Box::new(YamlTag {
                        name: tag.name,
                        data: other,
                    }));
                    return Err(Error::new(
                        ErrorKind::UnexpectedYamlNodeType,
                        format!("Expecting a sequence in tag, got {got}"),
                        start,
                        end,
                    ));
                }
            },
            _ if null => {
                // `a:` and `a: null` deserialize into an empty sequence,
                // matching serde_yaml.
                vec![]
            }
            other => {
                return Err(Error::new(
                    ErrorKind::UnexpectedYamlNodeType,
                    format!("Expecting a sequence, got {other}"),
                    start,
                    end,
                ));
            }
        };
        let access = SequenceAccess::new(data, self.path.clone());
        visitor.visit_seq(access)
    }

    fn deserialize_tuple<V>(
        self,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V>(
        self,
        _name: &'static str,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_seq(visitor)
    }

    fn deserialize_map<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let start = self.parsed.start;
        let end = self.parsed.end;
        let null = self.parsed.is_null();
        let parsed = std::mem::take(&mut self.parsed);
        let data = match parsed.data {
            ValueData::Map(v) => *v,
            ValueData::Tag(tag) => match tag.data {
                ValueData::Map(v) => *v,
                other => {
                    let got = ValueData::Tag(Box::new(YamlTag {
                        name: tag.name,
                        data: other,
                    }));
                    return Err(Error::new(
                        ErrorKind::UnexpectedYamlNodeType,
                        format!("Expecting a map in tag, got {got}"),
                        start,
                        end,
                    ));
                }
            },
            _ if null => {
                // `a:` and `a: null` deserialize into an empty map/struct,
                // matching serde_yaml.
                Default::default()
            }
            other => {
                return Err(Error::new(
                    ErrorKind::UnexpectedYamlNodeType,
                    format!("Expecting a map, got {other}"),
                    start,
                    end,
                ));
            }
        };
        let access = MappingAccess::new(data, self.path.clone());
        visitor.visit_map(access)
    }

    fn deserialize_struct<V>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_map(visitor)
    }

    fn deserialize_enum<V>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let access = ValueEnumAccess::new(std::mem::take(&mut self.parsed));

        visitor.visit_enum(access)
    }

    fn deserialize_identifier<V>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_str(visitor)
    }

    fn deserialize_ignored_any<V>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_any(visitor)
    }

    fn is_human_readable(&self) -> bool {
        true
    }
}
