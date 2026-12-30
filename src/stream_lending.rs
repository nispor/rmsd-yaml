// SPDX-License-Identifier: Apache-2.0

use std::{cell::RefCell, marker::PhantomData, rc::Rc};

use serde::de::{self, Visitor};

use crate::{
    Error, ErrorKind, YamlEvent, YamlParseOption, YamlPosition,
    event_de::event_stream_de::{
        EventCursor, LineIndex, StreamEventDeserializer,
    },
    parser_stream::StreamingParser,
};

#[derive(Debug, Default)]
struct StreamState {
    terminal: bool,
    pending_error: Option<Error>,
}

/// A lending, incremental multi-document deserializer over borrowed
/// YAML input.
///
/// A document borrows the stream until its deserialization finishes or
/// it is dropped, so two document cursors cannot advance the same
/// parser concurrently.
#[derive(Debug)]
pub struct BorrowedDeserializer<'de> {
    parser: StreamingParser<'de>,
    max_depth: usize,
    max_nodes: usize,
    started: bool,
    state: Rc<RefCell<StreamState>>,
    line_index: Rc<RefCell<LineIndex>>,
}

impl<'de> BorrowedDeserializer<'de> {
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(input: &'de str) -> Result<Self, Error> {
        Self::from_str_with_opt(input, YamlParseOption::default())
    }

    pub fn from_str_with_opt(
        input: &'de str,
        option: YamlParseOption,
    ) -> Result<Self, Error> {
        Ok(Self {
            parser: StreamingParser::new(input, option.max_depth)?,
            max_depth: option.max_depth,
            max_nodes: option.max_nodes,
            started: false,
            state: Rc::new(RefCell::new(StreamState::default())),
            line_index: Rc::new(RefCell::new(LineIndex::default())),
        })
    }

    pub fn next_document(
        &mut self,
    ) -> Result<Option<BorrowedDocumentDeserializer<'_, 'de>>, Error> {
        if let Some(error) = self.state.borrow_mut().pending_error.take() {
            return Err(error);
        }
        if self.state.borrow().terminal {
            return Ok(None);
        }
        if !self.started {
            let event = self.parser.next_event()?.ok_or_else(|| {
                Error::new(
                    ErrorKind::Bug,
                    "stream parser ended before StreamStart".to_string(),
                    YamlPosition::EOF,
                    YamlPosition::EOF,
                )
            })?;
            if !matches!(event, YamlEvent::StreamStart) {
                return Err(Error::new(
                    ErrorKind::Bug,
                    format!("Expecting StreamStart, but got {event:?}"),
                    YamlPosition::EOF,
                    YamlPosition::EOF,
                ));
            }
            self.started = true;
        }

        match self.parser.next_event()? {
            Some(YamlEvent::DocumentStart(..)) => {
                let input = self.parser.input();
                let cursor = EventCursor::new(Box::new(&mut self.parser));
                let inner = StreamEventDeserializer::new(
                    cursor,
                    input,
                    Rc::clone(&self.line_index),
                    self.max_depth,
                    self.max_nodes,
                );
                Ok(Some(BorrowedDocumentDeserializer {
                    inner,
                    state: Rc::clone(&self.state),
                    finished: false,
                    _input: PhantomData,
                }))
            }
            Some(YamlEvent::StreamEnd) | None => {
                self.state.borrow_mut().terminal = true;
                Ok(None)
            }
            Some(event) => {
                self.state.borrow_mut().terminal = true;
                Err(Error::new(
                    ErrorKind::Bug,
                    format!("Expecting DocumentStart, but got {event:?}"),
                    YamlPosition::EOF,
                    YamlPosition::EOF,
                ))
            }
        }
    }

    pub(crate) fn take_pending_error(&mut self) -> Option<Error> {
        self.state.borrow_mut().pending_error.take()
    }

    pub(crate) fn skip_next_document(
        &mut self,
    ) -> Result<(bool, Option<Error>), Error> {
        let Some(document) = self.next_document()? else {
            return Ok((false, None));
        };
        drop(document);
        Ok((true, self.take_pending_error()))
    }
}

/// A borrowed document cursor from [`BorrowedDeserializer`].
pub struct BorrowedDocumentDeserializer<'stream, 'de> {
    inner: StreamEventDeserializer<'stream, 'de>,
    state: Rc<RefCell<StreamState>>,
    finished: bool,
    _input: PhantomData<&'de str>,
}

impl BorrowedDocumentDeserializer<'_, '_> {
    fn finish<T>(&mut self, result: Result<T, Error>) -> Result<T, Error> {
        self.finished = true;
        match result {
            Ok(value) => {
                if let Err(error) = self.inner.finish_document() {
                    self.state.borrow_mut().terminal = true;
                    return Err(error);
                }
                Ok(value)
            }
            Err(error) => {
                self.state.borrow_mut().terminal = true;
                Err(error)
            }
        }
    }
}

impl Drop for BorrowedDocumentDeserializer<'_, '_> {
    fn drop(&mut self) {
        if !self.finished {
            self.finished = true;
            if let Err(error) = self.inner.skip_document() {
                let mut state = self.state.borrow_mut();
                state.terminal = true;
                state.pending_error = Some(error);
            }
        }
    }
}

macro_rules! forward_stream_document_method {
    ($method:ident) => {
        fn $method<V>(mut self, visitor: V) -> Result<V::Value, Error>
        where
            V: Visitor<'de>,
        {
            let result = (&mut self.inner).$method(visitor);
            self.finish(result)
        }
    };
}

impl<'de> de::Deserializer<'de> for BorrowedDocumentDeserializer<'_, 'de> {
    type Error = Error;

    forward_stream_document_method!(deserialize_any);
    forward_stream_document_method!(deserialize_bool);
    forward_stream_document_method!(deserialize_i8);
    forward_stream_document_method!(deserialize_i16);
    forward_stream_document_method!(deserialize_i32);
    forward_stream_document_method!(deserialize_i64);
    forward_stream_document_method!(deserialize_u8);
    forward_stream_document_method!(deserialize_u16);
    forward_stream_document_method!(deserialize_u32);
    forward_stream_document_method!(deserialize_u64);
    forward_stream_document_method!(deserialize_f32);
    forward_stream_document_method!(deserialize_f64);
    forward_stream_document_method!(deserialize_char);
    forward_stream_document_method!(deserialize_str);
    forward_stream_document_method!(deserialize_string);
    forward_stream_document_method!(deserialize_bytes);
    forward_stream_document_method!(deserialize_byte_buf);
    forward_stream_document_method!(deserialize_option);
    forward_stream_document_method!(deserialize_unit);
    forward_stream_document_method!(deserialize_seq);
    forward_stream_document_method!(deserialize_map);
    forward_stream_document_method!(deserialize_identifier);
    forward_stream_document_method!(deserialize_ignored_any);

    fn deserialize_unit_struct<V>(
        mut self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        let result = (&mut self.inner).deserialize_unit_struct(name, visitor);
        self.finish(result)
    }

    fn deserialize_newtype_struct<V>(
        mut self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        let result =
            (&mut self.inner).deserialize_newtype_struct(name, visitor);
        self.finish(result)
    }

    fn deserialize_tuple<V>(
        mut self,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        let result = (&mut self.inner).deserialize_tuple(len, visitor);
        self.finish(result)
    }

    fn deserialize_tuple_struct<V>(
        mut self,
        name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        let result =
            (&mut self.inner).deserialize_tuple_struct(name, len, visitor);
        self.finish(result)
    }

    fn deserialize_struct<V>(
        mut self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        let result =
            (&mut self.inner).deserialize_struct(name, fields, visitor);
        self.finish(result)
    }

    fn deserialize_enum<V>(
        mut self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        let result =
            (&mut self.inner).deserialize_enum(name, variants, visitor);
        self.finish(result)
    }

    fn is_human_readable(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;
    use crate::Value;

    #[test]
    fn lending_stream_deserializes_documents() {
        #[derive(Deserialize, PartialEq, Debug)]
        struct Document {
            name: String,
        }

        let mut stream = BorrowedDeserializer::from_str(
            "---\nname: first\n---\nname: second\n",
        )
        .unwrap();
        let first =
            Document::deserialize(stream.next_document().unwrap().unwrap())
                .unwrap();
        let second =
            Document::deserialize(stream.next_document().unwrap().unwrap())
                .unwrap();
        assert_eq!(first.name, "first");
        assert_eq!(second.name, "second");
        assert!(stream.next_document().unwrap().is_none());
    }

    #[test]
    fn dropping_a_document_skips_its_remaining_events() {
        let mut stream =
            BorrowedDeserializer::from_str("---\n- 1\n- 2\n---\n- 3\n")
                .unwrap();
        drop(stream.next_document().unwrap().unwrap());
        let second: Value =
            Value::deserialize(stream.next_document().unwrap().unwrap())
                .unwrap();
        assert_eq!(second, crate::from_str::<Value>("[3]").unwrap());
    }

    #[test]
    fn aliases_work_with_the_streaming_cursor() {
        let mut stream =
            BorrowedDeserializer::from_str("a: &value [1, 2]\nb: *value\n")
                .unwrap();
        let value: Value =
            Value::deserialize(stream.next_document().unwrap().unwrap())
                .unwrap();
        assert_eq!(
            value.get("b"),
            Some(&crate::from_str::<Value>("[1, 2]").unwrap())
        );
    }

    #[test]
    fn malformed_later_document_is_lazy() {
        let mut stream =
            BorrowedDeserializer::from_str("---\nname: first\n---\nbad: [\n")
                .unwrap();
        #[derive(Deserialize)]
        struct Document {
            name: String,
        }
        let first =
            Document::deserialize(stream.next_document().unwrap().unwrap())
                .unwrap();
        assert_eq!(first.name, "first");
        let error = match stream.next_document() {
            Ok(Some(document)) => Value::deserialize(document).unwrap_err(),
            Ok(None) => panic!("second document was not yielded"),
            Err(error) => error,
        };
        assert!(matches!(
            error.kind(),
            ErrorKind::UnfinishedSequenceIndicator
                | ErrorKind::LessIndentedWithoutParent
        ));
    }
}
