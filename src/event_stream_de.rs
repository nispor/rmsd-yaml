// SPDX-License-Identifier: Apache-2.0

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque},
    rc::Rc,
};

use serde::de::{
    self, DeserializeSeed, Deserializer as _, Expected, MapAccess, SeqAccess,
    VariantAccess, Visitor,
};

use crate::{
    Error, ErrorKind, Value, ValueData, ValueMeta, YamlEvent, YamlPosition,
    YamlScalarStyle, parser_stream::StreamingParser,
    variant::TagNameDeserializer,
};

/// A pull source of YAML events.
pub(crate) trait EventSource {
    fn next_event(&mut self) -> Result<Option<Rc<YamlEvent>>, Error>;
}

#[derive(Debug, Default)]
pub(crate) struct SliceEventSource {
    events: VecDeque<Rc<YamlEvent>>,
}

impl SliceEventSource {
    #[cfg(test)]
    pub(crate) fn new(events: impl IntoIterator<Item = YamlEvent>) -> Self {
        Self {
            events: events.into_iter().map(Rc::new).collect(),
        }
    }

    pub(crate) fn from_shared(
        events: impl IntoIterator<Item = Rc<YamlEvent>>,
    ) -> Self {
        Self {
            events: events.into_iter().collect(),
        }
    }
}

impl EventSource for SliceEventSource {
    fn next_event(&mut self) -> Result<Option<Rc<YamlEvent>>, Error> {
        Ok(self.events.pop_front())
    }
}

impl EventSource for StreamingParser<'_> {
    fn next_event(&mut self) -> Result<Option<Rc<YamlEvent>>, Error> {
        self.next_event().map(|event| event.map(Rc::new))
    }
}

impl EventSource for &mut StreamingParser<'_> {
    fn next_event(&mut self) -> Result<Option<Rc<YamlEvent>>, Error> {
        StreamingParser::next_event(self).map(|event| event.map(Rc::new))
    }
}

#[derive(Debug)]
struct AnchorCapture {
    name: String,
    events: Vec<Rc<YamlEvent>>,
}

#[derive(Debug, Default)]
pub(crate) struct AnchorStore {
    completed: HashMap<String, Vec<Rc<[Rc<YamlEvent>]>>>,
    collections: Vec<Option<AnchorCapture>>,
}

impl AnchorStore {
    fn observe(&mut self, event: &Rc<YamlEvent>) {
        for capture in self.collections.iter_mut().flatten() {
            capture.events.push(Rc::clone(event));
        }
        match event.as_ref() {
            YamlEvent::Scalar(Some(name), ..) => {
                self.completed
                    .entry(name.clone())
                    .or_default()
                    .push(Rc::from([Rc::clone(event)]));
            }
            YamlEvent::SequenceStart(Some(name), ..)
            | YamlEvent::MapStart(Some(name), ..) => {
                self.collections.push(Some(AnchorCapture {
                    name: name.clone(),
                    events: vec![Rc::clone(event)],
                }));
            }
            YamlEvent::SequenceStart(None, ..)
            | YamlEvent::MapStart(None, ..) => {
                self.collections.push(None);
            }
            YamlEvent::SequenceEnd(_) | YamlEvent::MapEnd(_) => {
                if let Some(capture) = self
                    .collections
                    .pop()
                    .expect("collection ended without a start")
                {
                    self.completed
                        .entry(capture.name)
                        .or_default()
                        .push(capture.events.into());
                }
            }
            _ => {}
        }
    }

    fn latest(
        &self,
        name: &str,
        pos: YamlPosition,
    ) -> Result<Vec<Rc<YamlEvent>>, Error> {
        self.completed
            .get(name)
            .and_then(|ranges| ranges.last())
            .map(|events| events.iter().cloned().collect())
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::UnknownAlias,
                    format!(
                        "Alias *{name} does not reference a node completed \
                         before it"
                    ),
                    pos,
                    pos,
                )
            })
    }
}

type BoxedSource<'a> = Rc<RefCell<Box<dyn EventSource + 'a>>>;

#[derive(Clone)]
pub(crate) struct EventCursor<'a> {
    source: BoxedSource<'a>,
    current: Rc<RefCell<Option<Rc<YamlEvent>>>>,
    anchors: Rc<RefCell<AnchorStore>>,
    observe_anchors: bool,
}

impl<'a> EventCursor<'a> {
    pub(crate) fn new(source: Box<dyn EventSource + 'a>) -> Self {
        Self {
            source: Rc::new(RefCell::new(source)),
            current: Rc::new(RefCell::new(None)),
            anchors: Rc::new(RefCell::new(AnchorStore::default())),
            observe_anchors: true,
        }
    }

    fn replay(
        events: Vec<Rc<YamlEvent>>,
        anchors: Rc<RefCell<AnchorStore>>,
    ) -> Self {
        Self {
            source: Rc::new(RefCell::new(Box::new(
                SliceEventSource::from_shared(events),
            ))),
            current: Rc::new(RefCell::new(None)),
            anchors,
            observe_anchors: false,
        }
    }

    pub(crate) fn peek(&self) -> Result<Option<Rc<YamlEvent>>, Error> {
        if let Some(event) = self.current.borrow().as_ref() {
            return Ok(Some(Rc::clone(event)));
        }
        let event = self.source.borrow_mut().next_event()?;
        if let Some(event) = &event {
            *self.current.borrow_mut() = Some(Rc::clone(event));
        }
        Ok(event)
    }

    pub(crate) fn advance(&self) -> Result<Option<Rc<YamlEvent>>, Error> {
        let event = match self.current.borrow_mut().take() {
            Some(event) => Some(event),
            None => self.source.borrow_mut().next_event()?,
        };
        if let Some(event) = &event
            && self.observe_anchors
        {
            self.anchors.borrow_mut().observe(event);
        }
        Ok(event)
    }

    pub(crate) fn capture_node(&self) -> Result<Vec<Rc<YamlEvent>>, Error> {
        let Some(first) = self.peek()? else {
            return Err(Error::new(
                ErrorKind::Bug,
                "cannot capture a node at end of event stream".to_string(),
                YamlPosition::EOF,
                YamlPosition::EOF,
            ));
        };
        let mut events = Vec::new();
        let mut depth = 0usize;
        loop {
            let event = self.advance()?.ok_or_else(|| {
                Error::new(
                    ErrorKind::Bug,
                    "event stream ended inside a captured node".to_string(),
                    YamlPosition::EOF,
                    YamlPosition::EOF,
                )
            })?;
            match event.as_ref() {
                YamlEvent::SequenceStart(..) | YamlEvent::MapStart(..) => {
                    depth += 1;
                }
                YamlEvent::SequenceEnd(_) | YamlEvent::MapEnd(_) => {
                    depth = depth.saturating_sub(1);
                }
                _ => {}
            }
            events.push(event);
            if matches!(
                first.as_ref(),
                YamlEvent::Scalar(..) | YamlEvent::Alias(..)
            ) || depth == 0
            {
                return Ok(events);
            }
        }
    }

    pub(crate) fn alias_cursor(
        &self,
        name: &str,
        pos: YamlPosition,
    ) -> Result<Self, Error> {
        let events = self.anchors.borrow().latest(name, pos)?;
        Ok(Self::replay(events, Rc::clone(&self.anchors)))
    }

    pub(crate) fn cursor_from_events(
        &self,
        events: impl IntoIterator<Item = Rc<YamlEvent>>,
    ) -> Self {
        Self::replay(events.into_iter().collect(), Rc::clone(&self.anchors))
    }
}

#[derive(Clone)]
pub(crate) struct StreamEventDeserializer<'src, 'de> {
    cursor: EventCursor<'src>,
    source: &'de str,
    line_index: Rc<RefCell<LineIndex>>,
    depth: usize,
    path: String,
    remaining_nodes: Rc<Cell<usize>>,
    max_depth: usize,
    max_nodes: usize,
    suppress_current_tag: bool,
}

impl<'src, 'de> StreamEventDeserializer<'src, 'de> {
    pub(crate) fn new(
        cursor: EventCursor<'src>,
        source: &'de str,
        line_index: Rc<RefCell<LineIndex>>,
        max_depth: usize,
        max_nodes: usize,
    ) -> Self {
        Self {
            cursor,
            source,
            line_index,
            depth: 0,
            path: String::new(),
            remaining_nodes: Rc::new(Cell::new(max_nodes)),
            max_depth,
            max_nodes,
            suppress_current_tag: false,
        }
    }

    fn child(&self) -> Self {
        Self {
            cursor: self.cursor.clone(),
            source: self.source,
            line_index: Rc::clone(&self.line_index),
            depth: self.depth,
            path: self.path.clone(),
            remaining_nodes: Rc::clone(&self.remaining_nodes),
            max_depth: self.max_depth,
            max_nodes: self.max_nodes,
            suppress_current_tag: false,
        }
    }

    fn with_cursor(
        &self,
        cursor: EventCursor<'src>,
        suppress_current_tag: bool,
    ) -> Self {
        Self {
            cursor,
            source: self.source,
            line_index: Rc::clone(&self.line_index),
            depth: self.depth,
            path: self.path.clone(),
            remaining_nodes: Rc::clone(&self.remaining_nodes),
            max_depth: self.max_depth,
            max_nodes: self.max_nodes,
            suppress_current_tag,
        }
    }

    fn peek(&self) -> Result<Option<Rc<YamlEvent>>, Error> {
        self.cursor.peek()
    }

    fn advance(&self) -> Result<Option<Rc<YamlEvent>>, Error> {
        self.cursor.advance()
    }

    fn event_start(event: &YamlEvent) -> YamlPosition {
        match event {
            YamlEvent::Scalar(_, _, _, _, start, _)
            | YamlEvent::SequenceStart(_, _, _, start)
            | YamlEvent::MapStart(_, _, _, start)
            | YamlEvent::Alias(_, start)
            | YamlEvent::DocumentStart(_, start)
            | YamlEvent::DocumentEnd(_, start) => *start,
            YamlEvent::StreamStart | YamlEvent::StreamEnd => YamlPosition::EOF,
            YamlEvent::SequenceEnd(pos) | YamlEvent::MapEnd(pos) => *pos,
        }
    }

    fn current_start(&self) -> Result<YamlPosition, Error> {
        Ok(self
            .peek()?
            .as_deref()
            .map(Self::event_start)
            .unwrap_or(YamlPosition::EOF))
    }

    fn direct_borrowed_scalar(&self) -> Result<Option<&'de str>, Error> {
        let Some(event) = self.peek()? else {
            return Ok(None);
        };
        let YamlEvent::Scalar(anchor, _, value, style, start, _) =
            event.as_ref()
        else {
            return Ok(None);
        };
        let Some(offset) = self
            .line_index
            .borrow_mut()
            .byte_offset(self.source, *start)
        else {
            return Ok(None);
        };
        let remaining = &self.source[offset..];
        if remaining.starts_with(value.as_str()) {
            return Ok(Some(&remaining[..value.len()]));
        }
        let candidate = match style {
            YamlScalarStyle::Plain => Some(remaining),
            YamlScalarStyle::SingleQuoted => remaining.strip_prefix('\''),
            YamlScalarStyle::DoubleQuoted => remaining.strip_prefix('"'),
            YamlScalarStyle::Literal | YamlScalarStyle::Folded => None,
        };
        if let Some(candidate) = candidate
            && candidate.starts_with(value.as_str())
        {
            return Ok(Some(&candidate[..value.len()]));
        }
        if anchor.is_some() {
            let line_end =
                remaining.find(['\r', '\n']).unwrap_or(remaining.len());
            if let Some(found) = remaining[..line_end].find(value.as_str()) {
                return Ok(Some(&remaining[found..found + value.len()]));
            }
        }
        Ok(None)
    }

    fn check_event(&self) -> Result<Rc<YamlEvent>, Error> {
        match self.peek()? {
            Some(event)
                if !matches!(
                    event.as_ref(),
                    YamlEvent::SequenceEnd(_)
                        | YamlEvent::MapEnd(_)
                        | YamlEvent::DocumentEnd(_, _)
                        | YamlEvent::StreamEnd
                ) =>
            {
                Ok(event)
            }
            _ => Err(self
                .invalid_error("unexpected end of event stream".to_string())),
        }
    }

    fn invalid_error(&self, message: String) -> Error {
        let pos = self.current_start().unwrap_or(YamlPosition::EOF);
        Error::new(ErrorKind::Bug, message, pos, pos)
    }

    fn effective_tag<'e>(&self, event: &'e YamlEvent) -> Option<&'e str> {
        if self.suppress_current_tag {
            return None;
        }
        match event {
            YamlEvent::Scalar(_, tag, ..)
            | YamlEvent::SequenceStart(_, tag, ..)
            | YamlEvent::MapStart(_, tag, ..) => tag.as_deref(),
            _ => None,
        }
    }

    fn scalar_value_from_parts(
        anchor: Option<String>,
        tag: Option<String>,
        value: String,
        style: YamlScalarStyle,
        start: YamlPosition,
        end: YamlPosition,
    ) -> Value {
        let mut scalar_style = Some(style);
        if let Some(tag) = tag.as_deref() {
            match tag {
                "<tag:yaml.org,2002:str>" | "<!>" => {
                    scalar_style = Some(YamlScalarStyle::SingleQuoted);
                }
                "<tag:yaml.org,2002:int>"
                | "<tag:yaml.org,2002:float>"
                | "<tag:yaml.org,2002:bool>"
                | "<tag:yaml.org,2002:null>" => {
                    scalar_style = Some(YamlScalarStyle::Plain);
                }
                _ => {}
            }
        }
        Value {
            data: ValueData::String(value),
            start,
            end,
            meta: ValueMeta {
                scalar_style,
                anchor,
                ..Default::default()
            },
        }
    }

    fn scalar_value(event: &YamlEvent) -> Option<Value> {
        let YamlEvent::Scalar(anchor, tag, value, style, start, end) = event
        else {
            return None;
        };
        Some(Self::scalar_value_from_parts(
            anchor.clone(),
            tag.clone(),
            value.clone(),
            *style,
            *start,
            *end,
        ))
    }

    fn scalar_value_owned(event: Rc<YamlEvent>) -> Option<Value> {
        match Rc::try_unwrap(event) {
            Ok(YamlEvent::Scalar(anchor, tag, value, style, start, end)) => {
                Some(Self::scalar_value_from_parts(
                    anchor, tag, value, style, start, end,
                ))
            }
            Ok(_) => None,
            Err(event) => Self::scalar_value(&event),
        }
    }

    fn charge_node(&self, event: &YamlEvent) -> Result<(), Error> {
        let remaining = self.remaining_nodes.get();
        if remaining == 0 {
            let pos = Self::event_start(event);
            return Err(Error::new(
                ErrorKind::AliasExpansionLimitExceeded,
                format!(
                    "YAML document deserializes more than {} value nodes; \
                     this is likely an anchor/alias expansion bomb",
                    self.max_nodes
                ),
                pos,
                pos,
            ));
        }
        self.remaining_nodes.set(remaining - 1);
        Ok(())
    }

    fn enter_collection(&self, event: &YamlEvent) -> Result<(), Error> {
        if self.depth >= self.max_depth {
            let pos = Self::event_start(event);
            return Err(Error::new(
                ErrorKind::RecursionLimitExceeded,
                format!(
                    "YAML node nesting exceeds the maximum supported depth of \
                     {}",
                    self.max_depth
                ),
                pos,
                pos,
            ));
        }
        Ok(())
    }

    fn node_description(event: &YamlEvent) -> String {
        match event {
            YamlEvent::Scalar(_, _, value, ..) => {
                format!("scalar {value:?}")
            }
            YamlEvent::SequenceStart(..) => "sequence".to_string(),
            YamlEvent::MapStart(..) => "map".to_string(),
            YamlEvent::Alias(name, _) => format!("alias *{name}"),
            other => format!("{other:?}"),
        }
    }

    fn unexpected(&self, expected: &str) -> Error {
        let Some(event) = self.peek().ok().flatten() else {
            return Error::new(
                ErrorKind::UnexpectedYamlNodeType,
                format!("Expecting {expected}, but got end of stream"),
                YamlPosition::EOF,
                YamlPosition::EOF,
            );
        };
        let pos = Self::event_start(&event);
        Error::new(
            ErrorKind::UnexpectedYamlNodeType,
            format!(
                "Expecting {expected}, but got {}",
                Self::node_description(&event)
            ),
            pos,
            pos,
        )
    }

    fn take_scalar(&mut self, expected: &str) -> Result<Value, Error> {
        let event = self.check_event()?;
        if let YamlEvent::Alias(name, pos) = event.as_ref() {
            let mut child =
                self.with_cursor(self.cursor.alias_cursor(name, *pos)?, false);
            let value = child.take_scalar(expected)?;
            self.advance()?;
            return Ok(value);
        }
        if !matches!(event.as_ref(), YamlEvent::Scalar(..)) {
            return Err(self.unexpected(expected));
        }
        self.charge_node(&event)?;
        self.advance()?;
        let value =
            Self::scalar_value_owned(event).expect("checked scalar event");
        Ok(value)
    }

    fn invalid_type_error<V>(
        kind: ErrorKind,
        visitor: &V,
        value: &Value,
    ) -> Error
    where
        V: Visitor<'de>,
    {
        let actual = value.unexpected();
        let expected: &dyn Expected = visitor;
        Error::new(
            kind,
            format!("invalid type: {actual}, expected {expected}"),
            value.start,
            value.end,
        )
    }

    fn deserialize_any_scalar<V>(
        &mut self,
        event: Rc<YamlEvent>,
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        self.charge_node(&event)?;
        self.advance()?;
        let value = Self::scalar_value_owned(event).expect("event is a scalar");
        if value.is_null() {
            visitor.visit_unit()
        } else if value.is_bool() {
            visitor.visit_bool(value.as_bool()?)
        } else if value.is_integer() {
            visitor.visit_u64(value.as_u64()?)
        } else if value.is_signed_integer() {
            visitor.visit_i64(value.as_i64()?)
        } else if value.is_float() {
            visitor.visit_f64(value.as_f64()?)
        } else {
            match value.data {
                ValueData::String(value) => visitor.visit_string(value),
                _ => unreachable!("scalar values always hold string data"),
            }
        }
    }

    fn skip_collection(&self, sequence: bool) -> Result<(), Error> {
        let mut depth = 0usize;
        loop {
            let Some(event) = self.peek()? else {
                return Err(self.invalid_error(
                    "event stream ended inside a collection".to_string(),
                ));
            };
            match event.as_ref() {
                YamlEvent::SequenceEnd(_) if sequence && depth == 0 => {
                    self.advance()?;
                    return Ok(());
                }
                YamlEvent::MapEnd(_) if !sequence && depth == 0 => {
                    self.advance()?;
                    return Ok(());
                }
                YamlEvent::SequenceStart(..) | YamlEvent::MapStart(..) => {
                    depth += 1;
                    self.advance()?;
                }
                YamlEvent::SequenceEnd(_) | YamlEvent::MapEnd(_) => {
                    depth = depth.saturating_sub(1);
                    self.advance()?;
                }
                _ => {
                    self.advance()?;
                }
            }
        }
    }

    pub(crate) fn finish_document(&self) -> Result<(), Error> {
        match self.peek()? {
            Some(event)
                if matches!(event.as_ref(), YamlEvent::DocumentEnd(..)) =>
            {
                self.advance()?;
                Ok(())
            }
            Some(event) => {
                let pos = Self::event_start(&event);
                Err(Error::new(
                    ErrorKind::UnexpectedYamlNodeType,
                    format!(
                        "Expecting document end, but got {}",
                        Self::node_description(&event)
                    ),
                    pos,
                    pos,
                ))
            }
            None => Err(Error::new(
                ErrorKind::UnexpectedYamlNodeType,
                "Event stream ended before the document end".to_string(),
                YamlPosition::EOF,
                YamlPosition::EOF,
            )),
        }
    }

    pub(crate) fn skip_document(&self) -> Result<(), Error> {
        loop {
            let Some(event) = self.advance()? else {
                return Ok(());
            };
            if matches!(event.as_ref(), YamlEvent::DocumentEnd(..)) {
                return Ok(());
            }
        }
    }
}

macro_rules! stream_deserialize_scalar {
    ($method:ident, $visit:ident, $convert:ident) => {
        fn $method<V>(self, visitor: V) -> Result<V::Value, Error>
        where
            V: Visitor<'de>,
        {
            let value = self.take_scalar(stringify!($method))?;
            match value.$convert() {
                Ok(value) => visitor.$visit(value),
                Err(error) => Err(StreamEventDeserializer::invalid_type_error(
                    error.kind(),
                    &visitor,
                    &value,
                )),
            }
        }
    };
}

impl<'de, 'src> de::Deserializer<'de>
    for &mut StreamEventDeserializer<'src, 'de>
{
    type Error = Error;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        let event = self.check_event()?;
        if let YamlEvent::Alias(name, pos) = event.as_ref() {
            let mut child =
                self.with_cursor(self.cursor.alias_cursor(name, *pos)?, false);
            let value = child.deserialize_any(visitor)?;
            self.advance()?;
            return Ok(value);
        }
        if let Some(tag) = self.effective_tag(&event).map(str::to_string) {
            let events = Rc::from(self.cursor.capture_node()?);
            let access = StreamEnumAccess::new(self.clone(), events, Some(tag));
            return visitor.visit_enum(access);
        }
        match event.as_ref() {
            YamlEvent::Scalar(..) => {
                self.deserialize_any_scalar(event, visitor)
            }
            YamlEvent::SequenceStart(..) => self.deserialize_seq(visitor),
            YamlEvent::MapStart(..) => self.deserialize_map(visitor),
            _ => Err(self.unexpected("a value")),
        }
    }

    stream_deserialize_scalar!(deserialize_bool, visit_bool, as_bool);
    stream_deserialize_scalar!(deserialize_i8, visit_i8, as_i8);
    stream_deserialize_scalar!(deserialize_i16, visit_i16, as_i16);
    stream_deserialize_scalar!(deserialize_i32, visit_i32, as_i32);
    stream_deserialize_scalar!(deserialize_i64, visit_i64, as_i64);
    stream_deserialize_scalar!(deserialize_u8, visit_u8, as_u8);
    stream_deserialize_scalar!(deserialize_u16, visit_u16, as_u16);
    stream_deserialize_scalar!(deserialize_u32, visit_u32, as_u32);
    stream_deserialize_scalar!(deserialize_u64, visit_u64, as_u64);
    stream_deserialize_scalar!(deserialize_f64, visit_f64, as_f64);
    stream_deserialize_scalar!(deserialize_char, visit_char, as_char);

    fn deserialize_f32<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_f64(visitor)
    }

    fn deserialize_str<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        let event = self.check_event()?;
        if let YamlEvent::Alias(name, pos) = event.as_ref() {
            let mut child =
                self.with_cursor(self.cursor.alias_cursor(name, *pos)?, false);
            let result = child.deserialize_str(visitor)?;
            self.advance()?;
            return Ok(result);
        }
        if let Some(borrowed) = self.direct_borrowed_scalar()? {
            let event = self.check_event()?;
            self.charge_node(&event)?;
            self.advance()?;
            return visitor.visit_borrowed_str(borrowed);
        }
        if matches!(event.as_ref(), YamlEvent::Scalar(..)) {
            self.charge_node(&event)?;
            self.advance()?;
            let YamlEvent::Scalar(_, _, value, ..) = event.as_ref() else {
                unreachable!("checked scalar event");
            };
            return visitor.visit_str(value);
        }
        Err(self.unexpected("a string"))
    }

    fn deserialize_string<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        let value = self.take_scalar("a string")?;
        match value.data {
            ValueData::String(value) => visitor.visit_string(value),
            _ => unreachable!("scalar values always hold string data"),
        }
    }

    fn deserialize_bytes<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_byte_buf(visitor)
    }

    fn deserialize_byte_buf<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        let event = self.check_event()?;
        if let YamlEvent::Alias(name, pos) = event.as_ref() {
            let mut child =
                self.with_cursor(self.cursor.alias_cursor(name, *pos)?, false);
            let value = child.deserialize_byte_buf(visitor)?;
            self.advance()?;
            return Ok(value);
        }
        if let YamlEvent::Scalar(_, Some(tag), value, _, start, end) =
            event.as_ref()
            && tag == "<tag:yaml.org,2002:binary>"
        {
            let bytes = crate::base64::decode(value).map_err(|error| {
                Error::new(
                    ErrorKind::InvalidNumber,
                    format!("Invalid base64 in !!binary tag: {error}"),
                    *start,
                    *end,
                )
            })?;
            self.charge_node(&event)?;
            self.advance()?;
            return visitor.visit_byte_buf(bytes);
        }
        let pos = StreamEventDeserializer::event_start(&event);
        Err(Error::new(
            ErrorKind::BytesUnsupported,
            "Deserializing bytes is not supported (expected !!binary tag)"
                .to_string(),
            pos,
            pos,
        ))
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        let event = self.check_event()?;
        if let YamlEvent::Alias(name, pos) = event.as_ref() {
            let mut child =
                self.with_cursor(self.cursor.alias_cursor(name, *pos)?, false);
            let value = child.deserialize_option(visitor)?;
            self.advance()?;
            return Ok(value);
        }
        if matches!(event.as_ref(), YamlEvent::Scalar(..)) {
            let value = StreamEventDeserializer::scalar_value(&event)
                .expect("event is a scalar");
            if self.effective_tag(&event).is_none() && value.is_null() {
                self.charge_node(&event)?;
                self.advance()?;
                return visitor.visit_none();
            }
        }
        visitor.visit_some(self)
    }

    fn deserialize_unit<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        let event = self.check_event()?;
        if let YamlEvent::Alias(name, pos) = event.as_ref() {
            let mut child =
                self.with_cursor(self.cursor.alias_cursor(name, *pos)?, false);
            let value = child.deserialize_unit(visitor)?;
            self.advance()?;
            return Ok(value);
        }
        if let YamlEvent::Scalar(_, _, _, _, start, end) = event.as_ref() {
            let value = StreamEventDeserializer::scalar_value(&event)
                .expect("event is a scalar");
            if self.effective_tag(&event).is_none() && value.is_null() {
                self.charge_node(&event)?;
                self.advance()?;
                return visitor.visit_unit();
            }
            return Err(Error::new(
                ErrorKind::UnexpectedYamlNodeType,
                format!("Expecting null, but got {}", value.data),
                *start,
                *end,
            ));
        }
        Err(self.unexpected("null"))
    }

    fn deserialize_unit_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_unit(visitor)
    }

    fn deserialize_newtype_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        let event = self.check_event()?;
        if let YamlEvent::Alias(name, pos) = event.as_ref() {
            let mut child =
                self.with_cursor(self.cursor.alias_cursor(name, *pos)?, false);
            let value = child.deserialize_seq(visitor)?;
            self.advance()?;
            return Ok(value);
        }
        if matches!(event.as_ref(), YamlEvent::SequenceStart(..)) {
            self.enter_collection(&event)?;
            self.charge_node(&event)?;
            self.advance()?;
            let mut child = self.child();
            child.depth += 1;
            let access = StreamSeqAccess {
                cursor: child,
                path: self.path.clone(),
                index: 0,
                empty: false,
            };
            let value = visitor.visit_seq(access)?;
            self.skip_collection(true)?;
            return Ok(value);
        }
        if matches!(event.as_ref(), YamlEvent::Scalar(..)) {
            let value = StreamEventDeserializer::scalar_value(&event)
                .expect("event is a scalar");
            if self.effective_tag(&event).is_none() && value.is_null() {
                self.charge_node(&event)?;
                self.advance()?;
                let access = StreamSeqAccess {
                    cursor: self.child(),
                    path: self.path.clone(),
                    index: 0,
                    empty: true,
                };
                return visitor.visit_seq(access);
            }
        }
        Err(self.unexpected("a sequence"))
    }

    fn deserialize_tuple<V>(
        self,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Error>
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
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_seq(visitor)
    }

    fn deserialize_map<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        let event = self.check_event()?;
        if let YamlEvent::Alias(name, pos) = event.as_ref() {
            let mut child =
                self.with_cursor(self.cursor.alias_cursor(name, *pos)?, false);
            let value = child.deserialize_map(visitor)?;
            self.advance()?;
            return Ok(value);
        }
        if matches!(event.as_ref(), YamlEvent::MapStart(..)) {
            self.enter_collection(&event)?;
            self.charge_node(&event)?;
            self.advance()?;
            let mut child = self.child();
            child.depth += 1;
            let access = StreamMapAccess {
                cursor: child,
                path: self.path.clone(),
                current_key: None,
                empty: false,
            };
            let value = visitor.visit_map(access)?;
            self.skip_collection(false)?;
            return Ok(value);
        }
        if matches!(event.as_ref(), YamlEvent::Scalar(..)) {
            let value = StreamEventDeserializer::scalar_value(&event)
                .expect("event is a scalar");
            if self.effective_tag(&event).is_none() && value.is_null() {
                self.charge_node(&event)?;
                self.advance()?;
                let access = StreamMapAccess {
                    cursor: self.child(),
                    path: self.path.clone(),
                    current_key: None,
                    empty: true,
                };
                return visitor.visit_map(access);
            }
        }
        Err(self.unexpected("a map"))
    }

    fn deserialize_struct<V>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error>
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
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        let event = self.check_event()?;
        if let YamlEvent::Alias(name, pos) = event.as_ref() {
            let mut child =
                self.with_cursor(self.cursor.alias_cursor(name, *pos)?, false);
            let value = child.deserialize_enum(_name, _variants, visitor)?;
            self.advance()?;
            return Ok(value);
        }
        let tag = self.effective_tag(&event).map(str::to_string);
        let events = Rc::from(self.cursor.capture_node()?);
        let access = StreamEnumAccess::new(self.clone(), events, tag);
        visitor.visit_enum(access)
    }

    fn deserialize_identifier<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_str(visitor)
    }

    fn deserialize_ignored_any<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_any(visitor)
    }

    fn is_human_readable(&self) -> bool {
        true
    }
}

struct StreamSeqAccess<'src, 'de> {
    cursor: StreamEventDeserializer<'src, 'de>,
    path: String,
    index: usize,
    empty: bool,
}

impl<'src, 'de> StreamSeqAccess<'src, 'de> {
    fn element_path(&self, index: usize) -> String {
        let mut path = self.path.clone();
        path.push('[');
        path.push_str(&index.to_string());
        path.push(']');
        path
    }
}

impl<'de, 'src> SeqAccess<'de> for StreamSeqAccess<'src, 'de> {
    type Error = Error;

    fn next_element_seed<K>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Error>
    where
        K: DeserializeSeed<'de>,
    {
        if self.empty {
            return Ok(None);
        }
        let Some(event) = self.cursor.peek()? else {
            return Ok(None);
        };
        if matches!(event.as_ref(), YamlEvent::SequenceEnd(_)) {
            return Ok(None);
        }
        let eager_path =
            !matches!(event.as_ref(), YamlEvent::Scalar(_, None, ..));
        let before = Some(event);
        let index = self.index;
        let old_path = eager_path.then(|| {
            let path = self.element_path(index);
            std::mem::replace(&mut self.cursor.path, path)
        });
        let result = seed.deserialize(&mut self.cursor);
        let used_path =
            old_path.map(|old| std::mem::replace(&mut self.cursor.path, old));
        self.index += 1;
        if result.is_ok()
            && self
                .cursor
                .peek()?
                .zip(before)
                .is_some_and(|(after, before)| Rc::ptr_eq(&after, &before))
        {
            return Err(self.cursor.invalid_error(
                "sequence element deserialized without consuming an event"
                    .to_string(),
            ));
        }
        result
            .map_err(|error| {
                let path =
                    used_path.unwrap_or_else(|| self.element_path(index));
                error.with_path(&path)
            })
            .map(Some)
    }

    fn size_hint(&self) -> Option<usize> {
        None
    }
}

enum CurrentKey {
    Event(Rc<YamlEvent>),
    AliasText(String),
}

struct StreamMapAccess<'src, 'de> {
    cursor: StreamEventDeserializer<'src, 'de>,
    path: String,
    current_key: Option<CurrentKey>,
    empty: bool,
}

impl<'src, 'de> StreamMapAccess<'src, 'de> {
    fn key_path_source(
        cursor: &StreamEventDeserializer<'src, 'de>,
        event: &Rc<YamlEvent>,
    ) -> Option<CurrentKey> {
        match event.as_ref() {
            YamlEvent::Scalar(..) => Some(CurrentKey::Event(Rc::clone(event))),
            YamlEvent::Alias(name, pos) => {
                let alias = cursor.with_cursor(
                    cursor.cursor.alias_cursor(name, *pos).ok()?,
                    false,
                );
                match alias.peek().ok()??.as_ref() {
                    YamlEvent::Scalar(_, _, value, ..) => {
                        Some(CurrentKey::AliasText(value.clone()))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn value_path(&self, key: Option<&CurrentKey>) -> String {
        let key_text = key.and_then(|key| match key {
            CurrentKey::Event(event) => match event.as_ref() {
                YamlEvent::Scalar(_, _, value, ..) => Some(value.as_str()),
                _ => None,
            },
            CurrentKey::AliasText(text) => Some(text.as_str()),
        });
        let Some(key_text) = key_text else {
            return self.path.clone();
        };
        if self.path.is_empty() {
            return key_text.to_string();
        }
        let mut path =
            String::with_capacity(self.path.len() + 1 + key_text.len());
        path.push_str(&self.path);
        path.push('.');
        path.push_str(key_text);
        path
    }
}

impl<'de, 'src> MapAccess<'de> for StreamMapAccess<'src, 'de> {
    type Error = Error;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Error>
    where
        K: DeserializeSeed<'de>,
    {
        if self.empty {
            return Ok(None);
        }
        let Some(event) = self.cursor.peek()? else {
            return Ok(None);
        };
        if matches!(event.as_ref(), YamlEvent::MapEnd(_)) {
            return Ok(None);
        }
        let current_key = Self::key_path_source(&self.cursor, &event);
        let before = Some(event);
        let old_path = std::mem::take(&mut self.cursor.path);
        let result = seed.deserialize(&mut self.cursor);
        self.cursor.path = old_path;
        self.current_key = current_key;
        if result.is_ok()
            && self
                .cursor
                .peek()?
                .zip(before)
                .is_some_and(|(after, before)| Rc::ptr_eq(&after, &before))
        {
            return Err(self.cursor.invalid_error(
                "mapping key deserialized without consuming an event"
                    .to_string(),
            ));
        }
        result.map(Some)
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Error>
    where
        V: DeserializeSeed<'de>,
    {
        if self.empty {
            return Err(Error::new(
                ErrorKind::UnexpectedYamlNodeType,
                "Expecting a map value, but none".to_string(),
                YamlPosition::EOF,
                YamlPosition::EOF,
            ));
        }
        let event = match self.cursor.peek()? {
            Some(event) if !matches!(event.as_ref(), YamlEvent::MapEnd(_)) => {
                event
            }
            _ => {
                return Err(Error::new(
                    ErrorKind::UnexpectedYamlNodeType,
                    "Expecting a map value, but none".to_string(),
                    YamlPosition::EOF,
                    YamlPosition::EOF,
                ));
            }
        };
        let key = self.current_key.take();
        let eager_path =
            !matches!(event.as_ref(), YamlEvent::Scalar(_, None, ..));
        let old_path = eager_path.then(|| {
            let path = self.value_path(key.as_ref());
            std::mem::replace(&mut self.cursor.path, path)
        });
        let result = seed.deserialize(&mut self.cursor);
        let used_path =
            old_path.map(|old| std::mem::replace(&mut self.cursor.path, old));
        result.map_err(|error| {
            let path =
                used_path.unwrap_or_else(|| self.value_path(key.as_ref()));
            error.with_path(&path)
        })
    }

    fn size_hint(&self) -> Option<usize> {
        None
    }
}

#[derive(Debug, Default)]
pub(crate) struct LineIndex {
    starts: Option<Vec<usize>>,
}

impl LineIndex {
    fn line_starts(&mut self, input: &str) -> &[usize] {
        self.starts.get_or_insert_with(|| {
            let bytes = input.as_bytes();
            let mut starts = vec![0usize];
            let mut i = 0usize;
            while i < bytes.len() {
                match bytes[i] {
                    b'\n' => {
                        starts.push(i + 1);
                        i += 1;
                    }
                    b'\r' => {
                        if bytes.get(i + 1) == Some(&b'\n') {
                            starts.push(i + 2);
                            i += 2;
                        } else {
                            starts.push(i + 1);
                            i += 1;
                        }
                    }
                    _ => i += 1,
                }
            }
            starts
        })
    }

    pub(crate) fn byte_offset(
        &mut self,
        input: &str,
        position: YamlPosition,
    ) -> Option<usize> {
        if position.line == 0 || position.column == 0 {
            return None;
        }
        let line_index = position.line - 1;
        let line_start = *self.line_starts(input).get(line_index)?;
        let line_end = self
            .starts
            .as_ref()
            .and_then(|starts| starts.get(line_index + 1))
            .copied()
            .unwrap_or(input.len());
        let mut column = 1usize;
        for (offset, _) in input[line_start..line_end].char_indices() {
            if column == position.column {
                return Some(line_start + offset);
            }
            column += 1;
        }
        (column == position.column).then_some(line_end)
    }
}

struct StreamEnumAccess<'src, 'de> {
    base: StreamEventDeserializer<'src, 'de>,
    events: Rc<[Rc<YamlEvent>]>,
    tag_name: Option<String>,
}

impl<'src, 'de> StreamEnumAccess<'src, 'de> {
    fn new(
        base: StreamEventDeserializer<'src, 'de>,
        events: Rc<[Rc<YamlEvent>]>,
        tag_name: Option<String>,
    ) -> Self {
        Self {
            base,
            events,
            tag_name,
        }
    }

    fn fresh(&self) -> StreamEventDeserializer<'src, 'de> {
        let cursor = self
            .base
            .cursor
            .cursor_from_events(self.events.iter().cloned());
        self.base.with_cursor(cursor, self.tag_name.is_some())
    }
}

impl<'de, 'src> de::EnumAccess<'de> for StreamEnumAccess<'src, 'de> {
    type Error = Error;
    type Variant = Self;

    fn variant_seed<V>(
        self,
        seed: V,
    ) -> Result<(V::Value, Self::Variant), Error>
    where
        V: DeserializeSeed<'de>,
    {
        if let Some(tag) = &self.tag_name {
            let value = seed.deserialize(TagNameDeserializer::new(tag))?;
            Ok((value, self))
        } else {
            let mut temporary = self.fresh();
            let value = seed.deserialize(&mut temporary)?;
            Ok((value, self))
        }
    }
}

impl<'de, 'src> VariantAccess<'de> for StreamEnumAccess<'src, 'de> {
    type Error = Error;

    fn unit_variant(self) -> Result<(), Error> {
        let cursor = self.fresh();
        let Some(event) = cursor.peek()? else {
            return Err(cursor.invalid_error(
                "enum variant ended before its value".to_string(),
            ));
        };
        if matches!(event.as_ref(), YamlEvent::Scalar(..)) {
            cursor.advance()?;
            Ok(())
        } else {
            let pos = StreamEventDeserializer::event_start(&event);
            Err(Error::new(
                ErrorKind::UnexpectedYamlNodeType,
                format!(
                    "Expecting enum/variant string, but got {}",
                    StreamEventDeserializer::node_description(&event)
                ),
                pos,
                pos,
            ))
        }
    }

    fn newtype_variant_seed<T>(self, seed: T) -> Result<T::Value, Error>
    where
        T: DeserializeSeed<'de>,
    {
        let mut inner = self.fresh();
        seed.deserialize(&mut inner)
    }

    fn tuple_variant<V>(
        self,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        let mut inner = self.fresh();
        inner.deserialize_seq(visitor)
    }

    fn struct_variant<V>(
        self,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        let mut inner = self.fresh();
        inner.deserialize_map(visitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::YamlScalarStyle;

    fn scalar(value: &str) -> YamlEvent {
        YamlEvent::Scalar(
            None,
            None,
            value.to_string(),
            YamlScalarStyle::Plain,
            YamlPosition::default(),
            YamlPosition::default(),
        )
    }

    #[test]
    fn cursor_advances_without_consuming_on_peek() {
        let cursor = EventCursor::new(Box::new(SliceEventSource::new([
            scalar("first"),
            scalar("second"),
        ])));
        assert!(matches!(
            cursor.peek().unwrap().as_deref(),
            Some(YamlEvent::Scalar(_, _, value, ..)) if value == "first"
        ));
        assert!(matches!(
            cursor.advance().unwrap().as_deref(),
            Some(YamlEvent::Scalar(_, _, value, ..)) if value == "first"
        ));
        assert!(matches!(
            cursor.peek().unwrap().as_deref(),
            Some(YamlEvent::Scalar(_, _, value, ..)) if value == "second"
        ));
    }

    #[test]
    fn capture_node_preserves_one_complete_collection() {
        let cursor = EventCursor::new(Box::new(SliceEventSource::new([
            YamlEvent::SequenceStart(
                None,
                None,
                crate::YamlCollectionStyle::Flow,
                YamlPosition::default(),
            ),
            scalar("item"),
            YamlEvent::SequenceEnd(YamlPosition::default()),
            scalar("tail"),
        ])));
        let captured = cursor.capture_node().unwrap();
        assert_eq!(captured.len(), 3);
        assert!(matches!(
            cursor.peek().unwrap().as_deref(),
            Some(YamlEvent::Scalar(_, _, value, ..)) if value == "tail"
        ));
    }

    #[test]
    fn line_index_maps_positions_to_byte_offsets() {
        let mut index = LineIndex::default();
        let input = "a\né:b\r\nc\r";
        assert_eq!(
            index.byte_offset(input, crate::YamlPosition::new(1, 1)),
            Some(0)
        );
        assert_eq!(
            index.byte_offset(input, crate::YamlPosition::new(2, 1)),
            Some(2)
        );
        assert_eq!(
            index.byte_offset(input, crate::YamlPosition::new(2, 2)),
            Some(4)
        );
        assert_eq!(
            index.byte_offset(input, crate::YamlPosition::new(2, 3)),
            Some(5)
        );
        assert_eq!(
            index.byte_offset(input, crate::YamlPosition::new(3, 1)),
            Some(8)
        );
        assert_eq!(
            index.byte_offset(input, crate::YamlPosition::new(4, 1)),
            Some(10)
        );
    }

    #[test]
    fn completed_anchor_can_be_replayed() {
        let cursor = EventCursor::new(Box::new(SliceEventSource::new([
            YamlEvent::Scalar(
                Some("node".to_string()),
                None,
                "value".to_string(),
                YamlScalarStyle::Plain,
                YamlPosition::default(),
                YamlPosition::default(),
            ),
            YamlEvent::Alias("node".to_string(), YamlPosition::default()),
        ])));
        cursor.advance().unwrap();
        let replay = cursor
            .alias_cursor("node", YamlPosition::default())
            .unwrap();
        assert!(matches!(
            replay.advance().unwrap().as_deref(),
            Some(YamlEvent::Scalar(_, _, value, ..)) if value == "value"
        ));
    }
}
