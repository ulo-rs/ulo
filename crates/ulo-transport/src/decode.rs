//! Describing a decode failure without the input. A decoder's own message quotes the value it
//! refused (`invalid type: string "..."`), so the message an extraction error carries is built
//! from structure alone: where the value sits, what kind of value was found, and what the type
//! expected.
//!
//! A codec decodes straight into the type. Only when that fails is the input parsed again into a
//! [`ParsedValue`] and the type deserialized from it through ulo's own deserializer, whose error
//! type, [`Misfit`], keeps what serde's constructors hand over that comes from the type and drops
//! what comes from the input. An `Expected` is written by the type's visitor, so its text is the
//! type's; an `Unexpected`, a variant name or a field name passed to `unknown_*` is the input's.

use std::error::Error;
use std::fmt;

use serde::Deserialize;
use serde::de::{
    self, DeserializeOwned, DeserializeSeed, Deserializer, EnumAccess, Expected, MapAccess, SeqAccess, Unexpected, VariantAccess, Visitor,
};
use ulo::{AppHandle, BoxError};

use crate::extract::ExtractError;

/// A value that did not decode as its type, described by structure alone: its path, the kind of
/// value found and what the type expected, as `` `user.age`: invalid type: string, expected u32 ``.
///
/// It is a `serde::de::Error`, so a deserializer of an extractor's own can use it as its error
/// type. Each constructor keeps what comes from the type and drops what comes from the input:
/// `invalid_type` and `invalid_value` keep the kind of the value found (`string`, `integer`) and
/// never its contents, `unknown_field` and `unknown_variant` keep the list the type accepts and
/// drop the caller's word, `invalid_length` keeps the length, a count, and `missing_field` and
/// `duplicate_field` the type's own field name. `custom` keeps none of its text, which a type's
/// own `Deserialize` writes and may format its input into, and reads `invalid value`. `Display`
/// and `Debug` print the same text.
///
/// ```
/// use ulo_transport::ParsedValue;
///
/// #[derive(serde::Deserialize)]
/// struct User { age: u32 }
///
/// let parsed: ParsedValue = serde_json::from_str(r#"{"age": "hunter2"}"#).unwrap();
/// let misfit = parsed.misfit::<User>().expect("a string is not a `u32`");
/// assert_eq!(misfit.to_string(), "`age`: invalid type: string, expected u32");
/// ```
pub struct Misfit {
    /// Innermost first, as the failure travels outward.
    path: Vec<Segment>,
    problem: Problem,
}

enum Segment {
    /// A struct field or an enum variant, named by the type.
    Field(&'static str),
    Index(usize),
    /// A map entry: its key is the caller's, so it prints as `<key>`.
    Key,
}

enum Problem {
    InvalidType { found: &'static str, expected: String },
    InvalidValue { found: &'static str, expected: String },
    InvalidLength { len: usize, expected: String },
    UnknownVariant(&'static [&'static str]),
    UnknownField(&'static [&'static str]),
    MissingField(&'static str),
    DuplicateField(&'static str),
    /// `custom`, its text dropped.
    Refused,
}

impl Misfit {
    fn of(problem: Problem) -> Self {
        Misfit { path: Vec::new(), problem }
    }

    fn at(mut self, segment: Segment) -> Self {
        self.path.push(segment);
        self
    }

    /// A type mismatch at a value of `found`'s kind, raised by the walk itself.
    fn found(found: &'static str, expected: &dyn Expected) -> Self {
        Misfit::of(Problem::InvalidType { found, expected: expected.to_string() })
    }
}

/// The kind of an unexpected value, never its contents. `Other` carries a description the
/// deserializer wrote, which may hold the value.
fn kind(unexpected: &Unexpected<'_>) -> &'static str {
    match unexpected {
        Unexpected::Bool(_) => "boolean",
        Unexpected::Unsigned(_) | Unexpected::Signed(_) => "integer",
        Unexpected::Float(_) => "floating point number",
        Unexpected::Char(_) => "character",
        Unexpected::Str(_) => "string",
        Unexpected::Bytes(_) => "byte array",
        Unexpected::Unit => "null",
        Unexpected::Option => "option",
        Unexpected::NewtypeStruct => "newtype struct",
        Unexpected::Seq => "sequence",
        Unexpected::Map => "map",
        Unexpected::Enum => "enum",
        Unexpected::UnitVariant => "unit variant",
        Unexpected::NewtypeVariant => "newtype variant",
        Unexpected::TupleVariant => "tuple variant",
        Unexpected::StructVariant => "struct variant",
        Unexpected::Other(_) => "other value",
    }
}

/// serde's wording for a list a type accepts: `` `a` ``, `` `a` or `b` ``, `` one of `a`, `b`, `c` ``.
fn one_of(f: &mut fmt::Formatter<'_>, names: &[&str]) -> fmt::Result {
    match names {
        [] => Ok(()),
        [one] => write!(f, "`{one}`"),
        [a, b] => write!(f, "`{a}` or `{b}`"),
        names => {
            f.write_str("one of ")?;
            for (i, name) in names.iter().enumerate() {
                if i > 0 {
                    f.write_str(", ")?;
                }
                write!(f, "`{name}`")?;
            }
            Ok(())
        }
    }
}

impl fmt::Display for Misfit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.path.is_empty() {
            f.write_str("`")?;
            for (i, segment) in self.path.iter().rev().enumerate() {
                match segment {
                    Segment::Index(index) => write!(f, "[{index}]")?,
                    Segment::Field(name) if i == 0 => f.write_str(name)?,
                    Segment::Field(name) => write!(f, ".{name}")?,
                    Segment::Key if i == 0 => f.write_str("<key>")?,
                    Segment::Key => f.write_str(".<key>")?,
                }
            }
            f.write_str("`: ")?;
        }
        match &self.problem {
            Problem::InvalidType { found, expected } => write!(f, "invalid type: {found}, expected {expected}"),
            Problem::InvalidValue { found, expected } => write!(f, "invalid value: {found}, expected {expected}"),
            Problem::InvalidLength { len, expected } => write!(f, "invalid length {len}, expected {expected}"),
            Problem::UnknownVariant([]) => f.write_str("unknown variant, there are no variants"),
            Problem::UnknownVariant(variants) => {
                f.write_str("unknown variant, expected ")?;
                one_of(f, variants)
            }
            Problem::UnknownField([]) => f.write_str("unknown field, there are no fields"),
            Problem::UnknownField(fields) => {
                f.write_str("unknown field, expected ")?;
                one_of(f, fields)
            }
            Problem::MissingField(field) => write!(f, "missing field `{field}`"),
            Problem::DuplicateField(field) => write!(f, "duplicate field `{field}`"),
            Problem::Refused => f.write_str("invalid value"),
        }
    }
}

impl fmt::Debug for Misfit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Error for Misfit {}

impl de::Error for Misfit {
    fn custom<T: fmt::Display>(_message: T) -> Self {
        Misfit::of(Problem::Refused)
    }

    fn invalid_type(unexpected: Unexpected<'_>, expected: &dyn Expected) -> Self {
        Misfit::of(Problem::InvalidType { found: kind(&unexpected), expected: expected.to_string() })
    }

    fn invalid_value(unexpected: Unexpected<'_>, expected: &dyn Expected) -> Self {
        Misfit::of(Problem::InvalidValue { found: kind(&unexpected), expected: expected.to_string() })
    }

    fn invalid_length(len: usize, expected: &dyn Expected) -> Self {
        Misfit::of(Problem::InvalidLength { len, expected: expected.to_string() })
    }

    fn unknown_variant(_variant: &str, expected: &'static [&'static str]) -> Self {
        Misfit::of(Problem::UnknownVariant(expected))
    }

    fn unknown_field(_field: &str, expected: &'static [&'static str]) -> Self {
        Misfit::of(Problem::UnknownField(expected))
    }

    fn missing_field(field: &'static str) -> Self {
        Misfit::of(Problem::MissingField(field))
    }

    fn duplicate_field(field: &'static str) -> Self {
        Misfit::of(Problem::DuplicateField(field))
    }
}

/// A value a self-describing codec parsed, JSON, CBOR or MessagePack, held to describe why a type
/// does not decode from it: `serde_json::from_slice::<ParsedValue>(bytes)`, then
/// [`misfit::<T>()`](Self::misfit). A map keeps its entries in the order written, so what is
/// reported does not depend on how a map type of the codec orders its keys.
///
/// Nothing here bounds the input: deserializing into a `ParsedValue` reads all of it. An extractor
/// with a codec of its own checks the length against [`DESCRIBED_UP_TO`](Self::DESCRIBED_UP_TO)
/// first, as [`decode_json`] does.
pub struct ParsedValue {
    root: Node,
    /// The source deserializer's, which a type such as `IpAddr` reads differently by.
    human_readable: bool,
}

enum Node {
    Null,
    Bool(bool),
    U64(u64),
    I64(i64),
    U128(u128),
    I128(i128),
    F64(f64),
    Str(String),
    Bytes(Vec<u8>),
    Seq(Vec<Node>),
    Map(Vec<(Node, Node)>),
}

impl ParsedValue {
    /// The longest input a codec parses a second time to describe why it does not fit. The tree
    /// costs about ten times the input in memory and a full parse in time, where the failed decode
    /// may have stopped at its first byte, so a longer input's failure is located by what its codec
    /// reports of where the decoder stopped, and names no type and no path: JSON by line and
    /// column, CBOR by byte offset where `ciborium` carries one, MessagePack by none, so its
    /// failure names its category alone. A position is a count and never a byte of the input.
    pub const DESCRIBED_UP_TO: usize = 256 * 1024;

    /// Why `T` does not decode from this value, or `None` when it does: deserialized through a
    /// deserializer whose error type is [`Misfit`].
    pub fn misfit<T: DeserializeOwned>(&self) -> Option<Misfit> {
        T::deserialize(Walk { node: &self.root, human_readable: self.human_readable }).err()
    }
}

impl<'de> Deserialize<'de> for ParsedValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let human_readable = deserializer.is_human_readable();
        let root = Node::deserialize(deserializer)?;
        Ok(ParsedValue { root, human_readable })
    }
}

impl<'de> Deserialize<'de> for Node {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(NodeVisitor)
    }
}

struct NodeVisitor;

impl<'de> Visitor<'de> for NodeVisitor {
    type Value = Node;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a self-describing value")
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Node, E> {
        Ok(Node::Bool(v))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Node, E> {
        Ok(Node::I64(v))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Node, E> {
        Ok(Node::U64(v))
    }

    fn visit_i128<E: de::Error>(self, v: i128) -> Result<Node, E> {
        Ok(Node::I128(v))
    }

    fn visit_u128<E: de::Error>(self, v: u128) -> Result<Node, E> {
        Ok(Node::U128(v))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Node, E> {
        Ok(Node::F64(v))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Node, E> {
        Ok(Node::Str(v.to_owned()))
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Node, E> {
        Ok(Node::Str(v))
    }

    fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<Node, E> {
        Ok(Node::Bytes(v.to_vec()))
    }

    fn visit_byte_buf<E: de::Error>(self, v: Vec<u8>) -> Result<Node, E> {
        Ok(Node::Bytes(v))
    }

    fn visit_none<E: de::Error>(self) -> Result<Node, E> {
        Ok(Node::Null)
    }

    fn visit_unit<E: de::Error>(self) -> Result<Node, E> {
        Ok(Node::Null)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Node, D::Error> {
        Node::deserialize(deserializer)
    }

    fn visit_newtype_struct<D: Deserializer<'de>>(self, deserializer: D) -> Result<Node, D::Error> {
        Node::deserialize(deserializer)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Node, A::Error> {
        let mut items = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(1024));
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(Node::Seq(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Node, A::Error> {
        let mut entries = Vec::with_capacity(map.size_hint().unwrap_or(0).min(1024));
        while let Some(entry) = map.next_entry()? {
            entries.push(entry);
        }
        // serde_json built with `arbitrary_precision` hands over a number read for no type as a
        // map of one entry under this key, the number's text its value.
        if let [(Node::Str(key), Node::Str(text))] = entries.as_slice()
            && key == SERDE_JSON_NUMBER
        {
            return Ok(number(text));
        }
        Ok(Node::Map(entries))
    }
}

/// The key serde_json's `arbitrary_precision` writes a number under.
const SERDE_JSON_NUMBER: &str = "$serde_json::private::Number";

/// A number from its JSON text: an integer when it is one, a float otherwise.
fn number(text: &str) -> Node {
    if let Ok(n) = text.parse::<u64>() {
        Node::U64(n)
    } else if let Ok(n) = text.parse::<i64>() {
        Node::I64(n)
    } else if let Ok(n) = text.parse::<u128>() {
        Node::U128(n)
    } else if let Ok(n) = text.parse::<i128>() {
        Node::I128(n)
    } else {
        Node::F64(text.parse().unwrap_or(f64::INFINITY))
    }
}

/// The kind a node is reported as, the names [`kind`] gives serde's.
fn node_kind(node: &Node) -> &'static str {
    match node {
        Node::Null => "null",
        Node::Bool(_) => "boolean",
        Node::U64(_) | Node::I64(_) | Node::U128(_) | Node::I128(_) => "integer",
        Node::F64(_) => "floating point number",
        Node::Str(_) => "string",
        Node::Bytes(_) => "byte array",
        Node::Seq(_) => "sequence",
        Node::Map(_) => "map",
    }
}

/// The deserializer over a [`ParsedValue`], read as `serde_json::Value`'s own deserializer reads
/// one: `null` is `None` to an `Option` and unit to anything else, an enum is a string or a map of
/// one entry, and a sequence or a map with entries left over is an `invalid_length`.
#[derive(Clone, Copy)]
struct Walk<'a> {
    node: &'a Node,
    human_readable: bool,
}

impl<'de> Walk<'de> {
    fn of(self, node: &'de Node) -> Walk<'de> {
        Walk { node, human_readable: self.human_readable }
    }

    fn seq<V: Visitor<'de>>(self, items: &'de [Node], visitor: V) -> Result<V::Value, Misfit> {
        let mut access = SeqWalk { walk: self, items: items.iter(), at: 0 };
        let value = visitor.visit_seq(&mut access)?;
        match access.items.len() {
            0 => Ok(value),
            _ => Err(de::Error::invalid_length(items.len(), &"fewer elements in array")),
        }
    }

    fn map<V: Visitor<'de>>(self, entries: &'de [(Node, Node)], names: &'static [&'static str], visitor: V) -> Result<V::Value, Misfit> {
        let mut access = MapWalk { walk: self, entries: entries.iter(), names, value: None };
        let value = visitor.visit_map(&mut access)?;
        match access.entries.len() {
            0 => Ok(value),
            _ => Err(de::Error::invalid_length(entries.len(), &"fewer elements in map")),
        }
    }
}

/// The segment a key names: the type's own name when the key is one of `names`, the struct's
/// fields or the enum's variants, and `<key>` otherwise.
fn segment(key: &Node, names: &'static [&'static str]) -> Segment {
    match key {
        Node::Str(key) => names.iter().find(|name| **name == key.as_str()).map_or(Segment::Key, |name| Segment::Field(name)),
        _ => Segment::Key,
    }
}

impl<'de> Deserializer<'de> for Walk<'de> {
    type Error = Misfit;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Misfit> {
        match self.node {
            Node::Null => visitor.visit_unit(),
            Node::Bool(v) => visitor.visit_bool(*v),
            Node::U64(v) => visitor.visit_u64(*v),
            Node::I64(v) => visitor.visit_i64(*v),
            Node::U128(v) => visitor.visit_u128(*v),
            Node::I128(v) => visitor.visit_i128(*v),
            Node::F64(v) => visitor.visit_f64(*v),
            Node::Str(v) => visitor.visit_borrowed_str(v),
            Node::Bytes(v) => visitor.visit_borrowed_bytes(v),
            Node::Seq(items) => self.seq(items, visitor),
            Node::Map(entries) => self.map(entries, &[], visitor),
        }
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Misfit> {
        match self.node {
            Node::Null => visitor.visit_none(),
            _ => visitor.visit_some(self),
        }
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(self, _name: &'static str, visitor: V) -> Result<V::Value, Misfit> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Misfit> {
        match self.node {
            Node::Map(entries) => self.map(entries, fields, visitor),
            Node::Seq(items) => self.seq(items, visitor),
            other => Err(Misfit::found(node_kind(other), &visitor)),
        }
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Misfit> {
        let (variant, content) = match self.node {
            Node::Str(_) => (self.node, None),
            Node::Map(entries) => match entries.as_slice() {
                [(variant, content)] => (variant, Some(content)),
                _ => return Err(de::Error::invalid_value(Unexpected::Map, &"map with a single key")),
            },
            other => return Err(Misfit::found(node_kind(other), &"string or map")),
        };
        let segment = segment(variant, variants);
        visitor.visit_enum(EnumWalk { walk: self, variant, content, segment })
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Misfit> {
        visitor.visit_unit()
    }

    /// serde_json reads an integer past `u64` as an `f64` for no type and exactly for a type asking
    /// for 128 bits, so an integral `f64` is offered as the integer.
    fn deserialize_u128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Misfit> {
        match self.node {
            Node::F64(v) if v.fract() == 0.0 && *v >= 0.0 && *v < u128::MAX as f64 => visitor.visit_u128(*v as u128),
            _ => self.deserialize_any(visitor),
        }
    }

    fn deserialize_i128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Misfit> {
        match self.node {
            Node::F64(v) if v.fract() == 0.0 && *v >= i128::MIN as f64 && *v < i128::MAX as f64 => visitor.visit_i128(*v as i128),
            _ => self.deserialize_any(visitor),
        }
    }

    fn is_human_readable(&self) -> bool {
        self.human_readable
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes byte_buf unit
        unit_struct seq tuple tuple_struct map identifier
    }
}

struct SeqWalk<'a> {
    walk: Walk<'a>,
    items: std::slice::Iter<'a, Node>,
    at: usize,
}

impl<'de> SeqAccess<'de> for SeqWalk<'de> {
    type Error = Misfit;

    fn next_element_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<Option<T::Value>, Misfit> {
        let Some(item) = self.items.next() else { return Ok(None) };
        let at = self.at;
        self.at += 1;
        seed.deserialize(self.walk.of(item)).map(Some).map_err(|error| error.at(Segment::Index(at)))
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.items.len())
    }
}

struct MapWalk<'a> {
    walk: Walk<'a>,
    entries: std::slice::Iter<'a, (Node, Node)>,
    /// The struct's fields, empty for a map.
    names: &'static [&'static str],
    value: Option<(&'a Node, Segment)>,
}

impl<'de> MapAccess<'de> for MapWalk<'de> {
    type Error = Misfit;

    /// A key's failure is the map's, not the entry's: an unknown field is reported at the struct.
    fn next_key_seed<K: DeserializeSeed<'de>>(&mut self, seed: K) -> Result<Option<K::Value>, Misfit> {
        let Some((key, value)) = self.entries.next() else { return Ok(None) };
        self.value = Some((value, segment(key, self.names)));
        seed.deserialize(Key(self.walk.of(key))).map(Some)
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, Misfit> {
        let Some((value, segment)) = self.value.take() else {
            return Err(de::Error::custom("a value was asked for before its key"));
        };
        seed.deserialize(self.walk.of(value)).map_err(|error| error.at(segment))
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.entries.len())
    }
}

/// A map key. A JSON key is always a string, and serde_json reads a number or a boolean the
/// type asks for out of it, which `HashMap<u32, _>` relies on; a key of a binary codec is read as
/// written.
struct Key<'a>(Walk<'a>);

macro_rules! parsed_key {
    ($($method:ident => $visit:ident: $ty:ty,)*) => {$(
        fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Misfit> {
            match self.0.node {
                Node::Str(text) => match text.parse::<$ty>() {
                    Ok(value) => visitor.$visit(value),
                    Err(_) => Err(Misfit::found("string", &visitor)),
                },
                _ => self.0.$method(visitor),
            }
        }
    )*};
}

impl<'de> Deserializer<'de> for Key<'de> {
    type Error = Misfit;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Misfit> {
        self.0.deserialize_any(visitor)
    }

    parsed_key! {
        deserialize_bool => visit_bool: bool,
        deserialize_i8 => visit_i8: i8,
        deserialize_i16 => visit_i16: i16,
        deserialize_i32 => visit_i32: i32,
        deserialize_i64 => visit_i64: i64,
        deserialize_i128 => visit_i128: i128,
        deserialize_u8 => visit_u8: u8,
        deserialize_u16 => visit_u16: u16,
        deserialize_u32 => visit_u32: u32,
        deserialize_u64 => visit_u64: u64,
        deserialize_u128 => visit_u128: u128,
        deserialize_f32 => visit_f32: f32,
        deserialize_f64 => visit_f64: f64,
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Misfit> {
        visitor.visit_some(self)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(self, _name: &'static str, visitor: V) -> Result<V::Value, Misfit> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Misfit> {
        self.0.deserialize_enum(name, variants, visitor)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Misfit> {
        self.0.deserialize_struct(name, fields, visitor)
    }

    fn is_human_readable(&self) -> bool {
        self.0.human_readable
    }

    serde::forward_to_deserialize_any! {
        char str string bytes byte_buf unit unit_struct seq tuple tuple_struct map identifier ignored_any
    }
}

struct EnumWalk<'a> {
    walk: Walk<'a>,
    variant: &'a Node,
    content: Option<&'a Node>,
    segment: Segment,
}

impl<'de> EnumAccess<'de> for EnumWalk<'de> {
    type Error = Misfit;
    type Variant = VariantWalk<'de>;

    fn variant_seed<V: DeserializeSeed<'de>>(self, seed: V) -> Result<(V::Value, VariantWalk<'de>), Misfit> {
        let variant = seed.deserialize(self.walk.of(self.variant))?;
        Ok((variant, VariantWalk { walk: self.walk, content: self.content, segment: self.segment }))
    }
}

struct VariantWalk<'a> {
    walk: Walk<'a>,
    content: Option<&'a Node>,
    segment: Segment,
}

impl<'de> VariantAccess<'de> for VariantWalk<'de> {
    type Error = Misfit;

    fn unit_variant(self) -> Result<(), Misfit> {
        match self.content {
            None | Some(Node::Null) => Ok(()),
            Some(other) => Err(Misfit::found(node_kind(other), &"unit variant").at(self.segment)),
        }
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, Misfit> {
        match self.content {
            Some(content) => seed.deserialize(self.walk.of(content)).map_err(|error| error.at(self.segment)),
            None => Err(Misfit::found("unit variant", &"newtype variant")),
        }
    }

    fn tuple_variant<V: Visitor<'de>>(self, _len: usize, visitor: V) -> Result<V::Value, Misfit> {
        match self.content {
            Some(Node::Seq(items)) => self.walk.seq(items, visitor).map_err(|error| error.at(self.segment)),
            Some(other) => Err(Misfit::found(node_kind(other), &"tuple variant").at(self.segment)),
            None => Err(Misfit::found("unit variant", &"tuple variant")),
        }
    }

    fn struct_variant<V: Visitor<'de>>(self, fields: &'static [&'static str], visitor: V) -> Result<V::Value, Misfit> {
        match self.content {
            Some(Node::Map(entries)) => self.walk.map(entries, fields, visitor).map_err(|error| error.at(self.segment)),
            Some(Node::Seq(items)) => self.walk.seq(items, visitor).map_err(|error| error.at(self.segment)),
            Some(other) => Err(Misfit::found(node_kind(other), &"struct variant").at(self.segment)),
            None => Err(Misfit::found("unit variant", &"struct variant")),
        }
    }
}

/// A body or payload that did not decode, described without its input: [`decode_json`] answers
/// one, and a codec of an extractor's own builds one from its decoder's error and a message
/// written from structure, a [`Misfit`]'s among them. [`into_extract`](Self::into_extract) makes it
/// the extraction failure.
///
/// `Display` and `Debug` print [`message`](Self::message). The decoder's own error, whose text
/// may quote the input, is kept for the [`ExtractError`] alone, reached through its source's
/// `Redacted::downcast_ref`, `serde_json::Error` for [`decode_json`]'s.
pub struct DecodeFailure {
    raw: BoxError,
    mismatch: bool,
    message: String,
}

impl DecodeFailure {
    /// Input that parses in the codec's syntax and does not fit the type: `Mismatched`. `raw` is
    /// the decoder's own error and `message` the text the caller reads, which must not quote the
    /// input.
    pub fn mismatched(raw: BoxError, message: String) -> Self {
        DecodeFailure { raw, mismatch: true, message }
    }

    /// Input that does not parse, or a codec whose decode and parse are one step: `Malformed`.
    /// `raw` and `message` as for [`mismatched`](Self::mismatched).
    pub fn malformed(raw: BoxError, message: String) -> Self {
        DecodeFailure { raw, mismatch: false, message }
    }

    /// Whether the input parses in the codec's syntax and does not fit the type,
    /// `ExtractError::Mismatched`, rather than input that does not parse,
    /// `ExtractError::Malformed`.
    pub fn is_mismatch(&self) -> bool {
        self.mismatch
    }

    /// What was wrong. [`decode_json`]'s is, for JSON that does not fit, the path, the kind of
    /// value found and what the type expected, as [`Misfit`] prints them, and for bytes that are
    /// not JSON, where the syntax broke, by line and column. A codec of an extractor's own writes
    /// its own, and the framework's CBOR payload decoder ends a failure it cannot describe with
    /// the byte offset, `at byte N`, where `ciborium` reports one. Never the input.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// `Mismatched` or `Malformed` naming `param`, its source printing [`message`](Self::message)
    /// with every registered secret replaced, as `AppHandle::redact` replaces them, and holding
    /// the decoder's error.
    pub fn into_extract(self, param: &'static str, app: &AppHandle) -> ExtractError {
        let source = app.redact_as(self.raw, self.message);
        if self.mismatch { ExtractError::mismatched(param, source) } else { ExtractError::malformed(param, source) }
    }
}

impl fmt::Display for DecodeFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl fmt::Debug for DecodeFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for DecodeFailure {}

/// `T` from JSON bytes, decoded by serde_json straight into `T`; on failure, the input is parsed
/// again as a [`ParsedValue`] and `T` read from it to build the [`Misfit`] the message prints, so
/// a decode that succeeds pays nothing for it.
///
/// The input is JSON that does not fit `T` when serde_json files the failure under `Data`, and
/// also under `Syntax` when the bytes are UTF-8 that parses as JSON read for no type: serde_json
/// raises a few refusals of valid JSON as syntax, a map key that is not the number the type asks
/// for, a number past `f64`, a lone surrogate escape, nesting past 128. JSON that does not fit and
/// that the [`ParsedValue`] cannot describe, the number past `f64` and the nesting among it, is
/// reported as bytes that are not JSON are: by what broke, where serde_json names it in a phrase of
/// its own, and by line and column.
///
/// An extractor turns the failure into its [`ExtractError`] with
/// [`DecodeFailure::into_extract`], which needs the app to redact with.
///
/// ```
/// use ulo_transport::decode_json;
///
/// #[derive(serde::Deserialize)]
/// struct Login { user: String, pin: u32 }
///
/// let login: Login = decode_json(br#"{"user": "ada", "pin": 1234}"#).unwrap();
/// assert_eq!((login.user.as_str(), login.pin), ("ada", 1234));
///
/// let refused = decode_json::<Login>(br#"{"user": "ada", "pin": "hunter2"}"#).err().unwrap();
/// assert!(refused.is_mismatch());
/// assert_eq!(refused.message(), "`pin`: invalid type: string, expected u32");
///
/// let broken = decode_json::<Login>(br#"{"user": "ada""#).err().unwrap();
/// assert!(!broken.is_mismatch());
/// assert_eq!(broken.message(), "EOF while parsing an object at line 1 column 14");
/// ```
pub fn decode_json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, DecodeFailure> {
    let raw = match serde_json::from_slice::<T>(bytes) {
        Ok(value) => return Ok(value),
        Err(raw) => raw,
    };
    let mismatch = match raw.classify() {
        serde_json::error::Category::Data => true,
        serde_json::error::Category::Syntax => {
            std::str::from_utf8(bytes).is_ok() && serde_json::from_slice::<de::IgnoredAny>(bytes).is_ok()
        }
        serde_json::error::Category::Eof | serde_json::error::Category::Io => false,
    };
    let described = if mismatch && bytes.len() <= ParsedValue::DESCRIBED_UP_TO {
        serde_json::from_slice::<ParsedValue>(bytes).ok().and_then(|parsed| parsed.misfit::<T>())
    } else {
        None
    };
    let message = match described {
        Some(misfit) => misfit.to_string(),
        None => located(&raw, mismatch),
    };
    let raw: BoxError = Box::new(raw);
    Err(if mismatch { DecodeFailure::mismatched(raw, message) } else { DecodeFailure::malformed(raw, message) })
}

/// What serde_json writes for each failure it raises itself, ahead of ` at line L column C`: the
/// texts of its `Syntax` and `Eof` codes, none of which holds input.
const SERDE_JSON_PHRASES: &[&str] = &[
    "EOF while parsing a list",
    "EOF while parsing an object",
    "EOF while parsing a string",
    "EOF while parsing a value",
    "expected `:`",
    "expected `,` or `]`",
    "expected `,` or `}`",
    "expected ident",
    "expected value",
    "expected `\"`",
    "invalid escape",
    "invalid number",
    "number out of range",
    "invalid unicode code point",
    "control character (\\u0000-\\u001F) found while parsing a string",
    "key must be a string",
    "invalid value: expected key to be a number in quotes",
    "float key must be finite (got NaN or +/-inf)",
    "lone leading surrogate in hex escape",
    "trailing comma",
    "trailing characters",
    "unexpected end of hex escape",
    "recursion limit exceeded",
];

/// A failure no [`Misfit`] describes, by its line and column and, when serde_json's text is one of
/// its own phrases and the position, that phrase. Any other text is dropped, so a phrase a later
/// serde_json writes with input in it never reaches the message.
fn located(raw: &serde_json::Error, mismatch: bool) -> String {
    let at = format!(" at line {} column {}", raw.line(), raw.column());
    let text = raw.to_string();
    let phrase = text.strip_suffix(at.as_str()).filter(|phrase| SERDE_JSON_PHRASES.contains(phrase));
    match (phrase, raw.classify()) {
        (Some(phrase), _) => format!("{phrase}{at}"),
        (None, serde_json::error::Category::Io) => "the JSON could not be read".to_owned(),
        (None, serde_json::error::Category::Eof) => format!("the JSON ends early{at}"),
        (None, _) if mismatch => format!("JSON the type does not accept{at}"),
        (None, _) => format!("not valid JSON{at}"),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde::Deserialize;
    use serde::de::DeserializeOwned;

    use super::decode_json;

    const PLANTED: &str = "planted";

    /// `decode_json`'s message for `body` decoded as `T`, asserted to hold no planted text under
    /// `Display`, `Debug` and `{:#?}`.
    fn message<T: DeserializeOwned>(body: &str) -> String {
        let Err(failure) = decode_json::<T>(body.as_bytes()) else { panic!("{body} decodes") };
        let message = failure.message().to_owned();
        for printed in [message.clone(), format!("{failure}"), format!("{failure:?}"), format!("{failure:#?}")] {
            assert!(!printed.contains(PLANTED), "{printed}");
        }
        message
    }

    #[derive(Debug, Deserialize)]
    #[allow(dead_code)]
    struct User {
        name: String,
        age: u32,
    }

    #[derive(Debug, Deserialize)]
    #[allow(dead_code)]
    enum Role {
        Admin,
        Member,
        Guest,
    }

    #[derive(Debug, Deserialize)]
    #[allow(dead_code)]
    struct Account {
        user: User,
        role: Role,
        tags: Vec<String>,
        pair: (u32, u32),
        scores: HashMap<String, u32>,
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct Strict {
        name: String,
    }

    fn account(user: &str, role: &str, tags: &str, pair: &str, scores: &str) -> String {
        format!(r#"{{"user": {user}, "role": {role}, "tags": {tags}, "pair": {pair}, "scores": {scores}}}"#)
    }

    const USER: &str = r#"{"name": "a", "age": 1}"#;

    /// The ruling's messages: the path, the kind found and what was expected, never the value.
    /// Planted breaks: `invalid_type` writing serde's `Unexpected`; `unknown_variant` keeping the
    /// variant; the path not tracked.
    #[test]
    fn a_misfit_names_the_path_the_kind_and_the_expected_type_and_never_the_value() {
        assert_eq!(message::<User>(r#"{"name": "a", "age": "hunter2-planted"}"#), "`age`: invalid type: string, expected u32");
        let nested = account(r#"{"name": "a", "age": "x-planted"}"#, r#""Admin""#, "[]", "[1, 2]", "{}");
        assert_eq!(message::<Account>(&nested), "`user.age`: invalid type: string, expected u32");
        let variant = account(USER, r#""Wizard-planted""#, "[]", "[1, 2]", "{}");
        assert_eq!(message::<Account>(&variant), "`role`: unknown variant, expected one of `Admin`, `Member`, `Guest`");
        let element = account(USER, r#""Admin""#, r#"["a", 7]"#, "[1, 2]", "{}");
        assert_eq!(message::<Account>(&element), "`tags[1]`: invalid type: integer, expected a string");
        let long = account(USER, r#""Admin""#, "[]", "[1, 2, 3]", "{}");
        assert_eq!(message::<Account>(&long), "`pair`: invalid length 3, expected fewer elements in array");
        let short = account(USER, r#""Admin""#, "[]", "[1]", "{}");
        assert_eq!(message::<Account>(&short), "`pair`: invalid length 1, expected a tuple of size 2");
        let keyed = account(USER, r#""Admin""#, "[]", "[1, 2]", r#"{"alice-planted": "x-planted"}"#);
        assert_eq!(message::<Account>(&keyed), "`scores.<key>`: invalid type: string, expected u32");
        assert_eq!(message::<User>(r#"{"name": "a-planted"}"#), "missing field `age`");
        assert_eq!(message::<Strict>(r#"{"name": "a", "nickname-planted": 1}"#), "unknown field, expected `name`");
        assert_eq!(message::<User>(r#"{"name": "a", "age": 1, "age": 2}"#), "duplicate field `age`");
        assert_eq!(message::<u32>(r#""hunter2-planted""#), "invalid type: string, expected u32");
        assert_eq!(message::<u8>("300"), "invalid value: integer, expected u8");
        assert_eq!(message::<bool>("1.5"), "invalid type: floating point number, expected a boolean");
        assert_eq!(message::<Role>(r#"{"Admin": 1, "Member": 2}"#), "invalid value: map, expected map with a single key");
    }

    /// A type's own `Deserialize` calling `Error::custom` with its input formatted in: the text is
    /// dropped. Planted break: `custom` keeping its message.
    #[test]
    fn a_custom_message_is_dropped_whatever_it_quotes() {
        #[derive(Debug)]
        struct Pin;
        impl<'de> Deserialize<'de> for Pin {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let input = String::deserialize(deserializer)?;
                Err(serde::de::Error::custom(format!("bad value {input}")))
            }
        }
        #[derive(Debug, Deserialize)]
        #[allow(dead_code)]
        struct Login {
            pin: Pin,
        }
        assert_eq!(message::<Login>(r#"{"pin": "hunter2-planted"}"#), "`pin`: invalid value");
    }

    /// A body past `DESCRIBED_UP_TO` is not parsed a second time: its failure is located by line
    /// and column. Planted break: the bound not checked.
    #[test]
    fn a_failure_past_the_described_bound_is_located_alone() {
        let long = format!(r#"{{"name": "a", "age": "planted", "pad": "{}"}}"#, "x".repeat(super::ParsedValue::DESCRIBED_UP_TO));
        assert_eq!(message::<User>(&long), "JSON the type does not accept at line 1 column 30");
    }

    /// An integer past `u64` written before the field that fails does not move the failure
    /// reported. Planted break: `deserialize_u128` forwarded to `deserialize_any`.
    #[test]
    fn a_wide_number_before_the_failure_does_not_move_it() {
        #[derive(Debug, Deserialize)]
        #[allow(dead_code)]
        struct Wide {
            big: u128,
            neg: i128,
            name: String,
        }
        let body = r#"{"big": 300000000000000000000000, "neg": -300000000000000000000000, "name": 7}"#;
        assert_eq!(message::<Wide>(body), "`name`: invalid type: integer, expected a string");
    }

    /// The first field in the order written is reported, whatever order a map of serde_json's
    /// keeps, `serde_json/preserve_order` on or off: `zeta` precedes `alpha` in the body and
    /// follows it sorted. Planted break: the walk over a `serde_json::Value`.
    #[test]
    fn the_failure_reported_is_the_first_written_whatever_the_map_order() {
        #[derive(Debug, Deserialize)]
        #[allow(dead_code)]
        struct Two {
            alpha: u32,
            zeta: u32,
        }
        assert_eq!(message::<Two>(r#"{"zeta": "a-planted", "alpha": "b-planted"}"#), "`zeta`: invalid type: string, expected u32");
        assert_eq!(message::<Two>(r#"{"alpha": "a-planted", "zeta": "b-planted"}"#), "`alpha`: invalid type: string, expected u32");
    }

    /// A failure no `Misfit` describes keeps serde_json's text only when it is one of serde_json's
    /// own phrases followed by the position: a `Data` failure's text, which quotes the input, is
    /// replaced. Planted break: `located` writing serde_json's text whatever it is.
    #[test]
    fn a_text_outside_serde_json_s_own_phrases_is_dropped() {
        let raw = serde_json::from_str::<u32>(r#""hunter2-planted""#).expect_err("a string into a `u32`");
        assert!(raw.to_string().contains(PLANTED), "serde_json's own text quotes the input: {raw}");
        assert_eq!(super::located(&raw, true), "JSON the type does not accept at line 1 column 17");
        let raw = serde_json::from_str::<Vec<u32>>("[").expect_err("cut off");
        assert_eq!(super::located(&raw, false), "EOF while parsing a list at line 1 column 1");
    }

    /// A body that is not JSON is located by line and column, and a refusal of valid JSON
    /// serde_json files as syntax is a misfit, a map key that is not the number asked for named
    /// by its kind.
    #[test]
    fn a_body_that_is_not_json_is_located_and_a_syntax_refusal_of_json_is_a_misfit() {
        let failure = decode_json::<User>(br#"{"name": "hunter2-planted"#).expect_err("cut off");
        assert!(!failure.is_mismatch());
        assert_eq!(failure.message(), "EOF while parsing a string at line 1 column 25");
        let failure = decode_json::<User>(br#"{"name": hunter2-planted}"#).expect_err("not JSON");
        assert!(!failure.is_mismatch());
        assert_eq!(failure.message(), "expected value at line 1 column 10");
        let failure = decode_json::<HashMap<u32, u32>>(br#"{"planted": 1}"#).expect_err("a key that is no number");
        assert!(failure.is_mismatch());
        assert_eq!(failure.message(), "invalid type: string, expected u32");
        let failure = decode_json::<f64>(b"1e400").expect_err("past f64");
        assert!(failure.is_mismatch());
        assert_eq!(failure.message(), "number out of range at line 1 column 5");
        assert_eq!(decode_json::<HashMap<u32, u32>>(br#"{"7": 1}"#).expect("a numeric key")[&7], 1);
    }
}
