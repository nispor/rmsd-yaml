// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{HashMap, hash_map::RandomState},
    hash::{BuildHasher, DefaultHasher, Hasher},
};

use serde::de::{DeserializeSeed, MapAccess};

use crate::{
    Error, ErrorKind, Value, YamlCollectionStyle, YamlDeserializer, YamlEvent,
    YamlParser, YamlPosition, YamlScalarStyle, YamlState,
    parser::{
        find_key_value_separator, flow_collection_is_key,
        is_document_end_marker, is_document_start_marker, strip_inline_comment,
        tab_content_is_block_node,
    },
};

const NO_INDEX: usize = usize::MAX;

#[derive(Clone, Default)]
struct MappingHasher {
    key_hasher: RandomState,
}

impl MappingHasher {
    fn key_hash(&self, key: &Value) -> u64 {
        self.key_hasher.hash_one(key)
    }
}

#[derive(Default)]
struct IdentityHasher(u64);

impl Hasher for IdentityHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for &byte in bytes {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
        }
        self.0 = hash;
    }

    fn write_u64(&mut self, value: u64) {
        self.0 = value;
    }
}

impl BuildHasher for MappingHasher {
    type Hasher = IdentityHasher;

    fn build_hasher(&self) -> Self::Hasher {
        IdentityHasher(0)
    }
}

#[derive(Clone, Default)]
pub struct Mapping {
    // Entries in insertion order. `pop()` removes from the end.
    entries: Vec<(Value, Value)>,
    // Maps a key hash to the most recently inserted entry with that hash.
    // Entries sharing a hash are chained through `next_same_hash`, which is
    // indexed in parallel with `entries`.
    index: HashMap<u64, usize, MappingHasher>,
    next_same_hash: Vec<usize>,
}

impl std::fmt::Debug for Mapping {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        struct Entries<'a>(&'a Mapping);

        impl std::fmt::Debug for Entries<'_> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_map().entries(self.0.iter()).finish()
            }
        }

        f.debug_tuple("Mapping").field(&Entries(self)).finish()
    }
}

impl PartialEq for Mapping {
    fn eq(&self, other: &Self) -> bool {
        if self.len() != other.len() {
            return false;
        }
        self.iter()
            .all(|(key, value)| other.get(key) == Some(value))
    }
}

impl Eq for Mapping {}

impl std::hash::Hash for Mapping {
    fn hash<H>(&self, state: &mut H)
    where
        H: Hasher,
    {
        let mut h: u64 = 0;
        for (k, v) in self.iter() {
            let mut hasher = DefaultHasher::new();
            k.hash(&mut hasher);
            v.hash(&mut hasher);
            h ^= hasher.finish();
        }
        state.write_u64(h);
    }
}

impl Mapping {
    pub fn new() -> Self {
        Self::default()
    }

    fn hash_key(&self, key: &Value) -> u64 {
        self.index.hasher().key_hash(key)
    }

    fn find_index(&self, key: &Value, hash: u64) -> Option<usize> {
        let mut current = self.index.get(&hash).copied();
        while let Some(idx) = current {
            if self.entries[idx].0 == *key {
                return Some(idx);
            }
            let next = self.next_same_hash[idx];
            current = (next != NO_INDEX).then_some(next);
        }
        None
    }

    fn insert_with_hash(&mut self, key: Value, val: Value, hash: u64) {
        if let Some(idx) = self.find_index(&key, hash) {
            self.entries[idx].1 = val;
            return;
        }
        let idx = self.entries.len();
        let previous = self.index.insert(hash, idx).unwrap_or(NO_INDEX);
        self.next_same_hash.push(previous);
        self.entries.push((key, val));
    }

    pub fn insert(&mut self, key: Value, val: Value) {
        let hash = self.hash_key(&key);
        self.insert_with_hash(key, val, hash);
    }

    fn get_with_hash(&self, key: &Value, hash: u64) -> Option<&Value> {
        self.find_index(key, hash).map(|idx| &self.entries[idx].1)
    }

    pub fn get(&self, key: &Value) -> Option<&Value> {
        let hash = self.hash_key(key);
        self.get_with_hash(key, hash)
    }

    pub fn contains_key(&self, key: &Value) -> bool {
        self.get(key).is_some()
    }

    fn pop_with_hash(&mut self, hash: u64) -> Option<(Value, Value)> {
        let (key, value) = self.entries.pop()?;
        let next = self.next_same_hash.pop().expect("parallel vectors");
        // Entries are only ever removed from the end, so the removed entry
        // is the head of its hash chain.
        debug_assert_eq!(self.index.get(&hash), Some(&self.entries.len()));
        if next == NO_INDEX {
            self.index.remove(&hash);
        } else {
            self.index.insert(hash, next);
        }
        Some((key, value))
    }

    pub fn pop(&mut self) -> Option<(Value, Value)> {
        let hash = self.entries.last().map(|(key, _)| self.hash_key(key))?;
        self.pop_with_hash(hash)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Value, &Value)> {
        self.entries.iter().map(|(key, value)| (key, value))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MappingAccess {
    data: Mapping,
    // Used to cache key drained from data
    cached_key: Option<Value>,
    // Used to cache value drained from data
    cached_value: Option<Value>,
    // Path of the mapping itself, e.g. `config[0]`, used to build the
    // value path (`config[0].cwnd`) for `invalid type` errors.
    path: String,
    // Key of the entry whose value is being deserialized.
    current_key: Option<Value>,
}

impl MappingAccess {
    pub(crate) fn new(data: Mapping, path: String) -> Self {
        Self {
            data,
            cached_key: None,
            cached_value: None,
            path,
            current_key: None,
        }
    }
}

impl<'de> MapAccess<'de> for MappingAccess {
    type Error = Error;

    fn next_key_seed<K>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Self::Error>
    where
        K: DeserializeSeed<'de>,
    {
        let key = if let Some(k) = self.cached_key.take() {
            k
        } else if let Some((k, v)) = self.data.pop() {
            self.cached_value = Some(v);
            k
        } else {
            return Ok(None);
        };
        self.current_key = Some(key.clone());

        seed.deserialize(&mut YamlDeserializer {
            parsed: key,
            path: String::new(),
        })
        .map(Some)
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
    where
        V: DeserializeSeed<'de>,
    {
        let value = if let Some(v) = self.cached_value.take() {
            v
        } else if let Some((k, v)) = self.data.pop() {
            self.cached_key = Some(k);
            v
        } else {
            return Err(Error::new(
                ErrorKind::UnexpectedYamlNodeType,
                "Expecting a map value, but none".to_string(),
                YamlPosition::EOF,
                YamlPosition::EOF,
            ));
        };

        let mut path = self.path.clone();
        if let Some(key) = self.current_key.take()
            && let Ok(key) = key.as_str()
        {
            if path.is_empty() {
                path = key.to_string();
            } else {
                path.push('.');
                path.push_str(key);
            }
        }

        seed.deserialize(&mut YamlDeserializer {
            parsed: value,
            path: path.clone(),
        })
        .map_err(|e| e.with_path(&path))
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.data.len())
    }
}

impl<'a> YamlParser<'a> {
    /// Consume the scanner till a block map is finished.
    pub(crate) fn handle_block_map(
        &mut self,
        first_indent_count: usize,
        rest_indent_count: usize,
        anchor: Option<String>,
        tag: Option<String>,
    ) -> Result<(), Error> {
        self.handle_block_map_with_key_props(
            first_indent_count,
            rest_indent_count,
            anchor,
            tag,
            None,
        )
    }

    fn handle_block_map_with_key_props(
        &mut self,
        first_indent_count: usize,
        rest_indent_count: usize,
        anchor: Option<String>,
        tag: Option<String>,
        key_props: Option<(Option<String>, Option<String>)>,
    ) -> Result<(), Error> {
        log::trace!(
            "handle_block_map {first_indent_count} {rest_indent_count} {:?}",
            self.scanner.remains()
        );
        let saved_block_indent = self.block_indent;
        let saved_map_key_indent = self.map_key_indent;
        let saved_pending_key_props = self.pending_key_props_len();
        self.block_indent = Some(rest_indent_count);
        self.map_key_indent = None;
        self.push_event(YamlEvent::MapStart(
            anchor,
            tag,
            YamlCollectionStyle::Block,
            self.scanner.next_pos,
        ));
        if let Some((anchor, tag)) = key_props {
            self.defer_key_props(anchor, tag);
        }
        self.push_state(YamlState::InBlockMapKey);
        let mut value_first_indent_count = first_indent_count;
        let mut value_rest_indent_count = first_indent_count;
        let mut is_first_line = true;
        while let Some(line) = self.scanner.peek_line() {
            let pre_pos = self.scanner.done_pos;
            if line.chars().all(|c| matches!(c, ' ' | '\t' | '\r' | '\n')) {
                self.scanner.next_line();
                continue;
            }
            let cur_indent = line.chars().take_while(|c| *c == ' ').count();
            let desired_indent_count = if is_first_line {
                is_first_line = false;
                first_indent_count
            } else {
                rest_indent_count
            };

            if cur_indent < desired_indent_count {
                break;
            }

            let trimmed_line = line.trim_start_matches(' ');
            if trimmed_line.starts_with('#')
                && self.scanner.done_pos.line != self.scanner.next_pos.line
            {
                // Comment lines do not belong to the mapping. The
                // line-start check excludes trailing content on a line
                // that is still being processed, e.g. `key: "v"# bad`.
                self.scanner.advance_till_linebreak();
                continue;
            }
            if trimmed_line.starts_with('#')
                && self.scanner.done_pos.line == self.scanner.next_pos.line
            {
                // A trailing comment on the line where the previous
                // node ended (e.g. `a: "v" # comment`): the comment is
                // a presentation detail, consume it and move on.
                self.scanner.advance_till_linebreak();
                continue;
            }
            if is_document_end_marker(line) {
                // Document end marker: leave it for the stream handler.
                break;
            }
            if is_document_start_marker(line) {
                // Document start marker: the mapping ends here.
                break;
            }

            if self.cur_state().is_block_map_value() {
                self.handle_node(
                    value_first_indent_count,
                    value_rest_indent_count,
                    None,
                    None,
                )?;
                self.pop_state();
                // Back to key mode for the next iteration.
                self.push_state(YamlState::InBlockMapKey);
            } else {
                if !self.cur_state().is_block_map_key() {
                    self.push_state(YamlState::InBlockMapKey);
                }
                // YAML 1.2.2 SPEC, 7.3.3. Plain Style:
                //      Plain scalars are further restricted to a single line
                //      when contained inside an implicit key.
                // All keys of a block mapping must sit at the same
                // column as the first key (YAML 1.2.2 SPEC, 8.2.2);
                // a key at a different indentation is an error (e.g.
                // `map:\n  key1: v\n key2: v`).
                if let Some(key_indent) = self.map_key_indent {
                    if cur_indent != key_indent {
                        return Err(Error::new(
                            ErrorKind::LessIndentedWithoutParent,
                            format!(
                                "A block mapping key must sit at column \
                                 {key_indent} like the first key, but got: \
                                 {line}"
                            ),
                            self.scanner.next_pos,
                            self.scanner.next_pos,
                        ));
                    }
                } else {
                    // The key's own column: for a key that follows
                    // content on the same line (e.g. a block sequence
                    // entry) that is the scanner's column, otherwise
                    // the line's indentation.
                    self.map_key_indent = if self.scanner.done_pos.line
                        == self.scanner.next_pos.line
                    {
                        Some(self.scanner.next_pos.column.saturating_sub(1))
                    } else {
                        Some(cur_indent)
                    };
                }
                let trimmed_key = line.trim_start_matches(' ');
                if trimmed_key.starts_with('\t')
                    && tab_content_is_block_node(
                        trimmed_key.trim_start_matches('\t'),
                    )
                {
                    // A tab in the key indentation followed by
                    // block-node-looking content is invalid.
                    return Err(Error::new(
                        ErrorKind::InvalidStartOfToken,
                        "Tab(\\t) cannot be used as indentation in a mapping \
                         key"
                        .to_string(),
                        self.scanner.next_pos,
                        self.scanner.next_pos,
                    ));
                }
                let mut value_anchor = None;
                let mut value_tag = None;
                // Captured before any implicit key arm consumes input,
                // so the implicit-key length limit can be measured up
                // to the `:` indicator (YAML 1.2.2 SPEC, productions
                // [154]/[155]). Explicit (`?`) and empty (`:`) key
                // entries `continue` before the check below.
                let key_span_start_remains = self.scanner.remains();
                if trimmed_key == "?"
                    || trimmed_key.starts_with("? ")
                    || trimmed_key.starts_with("?\t")
                {
                    log::trace!(
                        "handle_block_map explicit key: {trimmed_key:?}"
                    );
                    // Explicit key (YAML 1.2.2 SPEC, 8.2.4), e.g.
                    //     ? explicit key
                    //     : value
                    self.scanner.advance(cur_indent);
                    self.scanner.next_char(); // consume '?'
                    let key_line = self.scanner.next_pos.line;
                    self.skip_block_indicator_separation(
                        trimmed_key.starts_with("?\t"),
                    )?;
                    // Consume the line break (and any comment or empty
                    // lines) after a lone `?`, leaving the scanner at
                    // the start of the next content line so its
                    // indentation stays intact; stop at same-line key
                    // content.
                    self.skip_comment_and_empty_lines();
                    self.begin_event_capture();
                    self.handle_explicit_key(key_line)?;
                    self.pop_state();
                    self.push_state(YamlState::InBlockMapValue);
                    self.scanner.skip_flow_separation();
                    let mut value_consumed = false;
                    let mut key_capture_ended = false;
                    if self.scanner.peek_char() == Some(':')
                        && matches!(
                            self.scanner.remains().chars().nth(1),
                            None | Some(' ')
                                | Some('\t')
                                | Some('\n')
                                | Some('\r')
                                | Some('#')
                        )
                        && self.scanner.next_pos.line == key_line
                    {
                        // A same-line `: value` after a non-plain key:
                        // the key and the value form a compact
                        // single-pair mapping which is this entry's key
                        // (YAML 1.2.2 SPEC, 8.2.2, Example 8.19); the
                        // entry's own value stays empty unless a `: `
                        // line follows. Plain-scalar keys never arrive
                        // here: `handle_explicit_key()` re-parses them
                        // as compact mappings up front.
                        let key_events = self.end_event_capture();
                        key_capture_ended = true;
                        self.push_event(YamlEvent::MapStart(
                            None,
                            None,
                            YamlCollectionStyle::Block,
                            self.scanner.next_pos,
                        ));
                        self.emit_events(key_events);
                        self.scanner.next_char(); // consume ':'
                        self.parse_explicit_value_after_colon()?;
                        self.push_event(YamlEvent::MapEnd(
                            self.scanner.done_pos,
                        ));
                        self.scanner.skip_flow_separation();
                    }
                    if !key_capture_ended {
                        let key_events = self.end_event_capture();
                        self.emit_events(key_events);
                    }
                    if self.scanner.peek_char() == Some(':')
                        && matches!(
                            self.scanner.remains().chars().nth(1),
                            None | Some(' ')
                                | Some('\t')
                                | Some('\n')
                                | Some('\r')
                                | Some('#')
                        )
                    {
                        // The explicit value line `: value` must sit at
                        // the mapping's key column (YAML 1.2.2 SPEC,
                        // 8.2.2, production [191]); a less or more
                        // indented `:` belongs to an outer context.
                        let value_column = self.map_key_indent.unwrap_or(0) + 1;
                        if self.scanner.next_pos.column == value_column {
                            self.scanner.next_char(); // consume ':'
                            self.parse_explicit_value_after_colon()?;
                            value_consumed = true;
                        }
                    }
                    if !value_consumed {
                        // Explicit key without a value.
                        self.push_event(YamlEvent::Scalar(
                            None,
                            None,
                            String::new(),
                            YamlScalarStyle::Plain,
                            self.scanner.done_pos,
                            self.scanner.done_pos,
                        ));
                    }
                    self.pop_state();
                    // Back to key mode for the next iteration.
                    self.push_state(YamlState::InBlockMapKey);
                    continue;
                } else if trimmed_key == ":"
                    || trimmed_key.starts_with(": ")
                    || trimmed_key.starts_with(":\t")
                    || trimmed_key.starts_with(":#")
                {
                    // An explicit entry with an empty key, e.g.
                    // `: value` or `: # comment` (YAML 1.2.2 SPEC,
                    // 8.2.4). The `:` must sit at the mapping's key
                    // column (production [191]); a differently indented
                    // `:` line is an error.
                    let key_column = self.map_key_indent.unwrap_or(0) + 1;
                    if self.scanner.next_pos.column != key_column {
                        return Err(Error::new(
                            ErrorKind::InvalidImplicitKey,
                            format!(
                                "An explicit value line must sit at the \
                                 mapping's key column {key_column}, but got: \
                                 {line}"
                            ),
                            self.scanner.next_pos,
                            self.scanner.next_pos,
                        ));
                    }
                    log::trace!(
                        "handle_block_map explicit empty key: {trimmed_key:?}"
                    );
                    self.scanner.advance(cur_indent);
                    self.scanner.next_char(); // consume ':'
                    let pos = self.scanner.done_pos;
                    self.push_event(YamlEvent::Scalar(
                        None,
                        None,
                        String::new(),
                        YamlScalarStyle::Plain,
                        pos,
                        pos,
                    ));
                    self.pop_state();
                    self.push_state(YamlState::InBlockMapValue);
                    self.parse_explicit_value_after_colon()?;
                    self.pop_state();
                    self.push_state(YamlState::InBlockMapKey);
                    continue;
                } else if trimmed_key.starts_with('&') {
                    // e.g. `&a a: b` or `&key [a]: v`: the anchor belongs
                    // to the key node, not the map. After stripping the
                    // anchor, the remains act as a line starting at the
                    // scanner position.
                    self.scanner.advance(cur_indent);
                    let key_anchor = Some(self.handle_anchor()?);
                    while self.scanner.peek_char() == Some(' ') {
                        self.scanner.next_char();
                    }
                    match self.scanner.peek_char() {
                        Some('[') => {
                            self.handle_flow_seq(key_anchor, None)?;
                            self.expect_colon_after_key()?;
                        }
                        Some('{') => {
                            self.handle_flow_map(key_anchor, None)?;
                            self.expect_colon_after_key()?;
                        }
                        Some('\'') | Some('"') => {
                            // An anchored quoted key, e.g.
                            // `&anchor 'key': value`.
                            self.handle_scalar(0, 0, key_anchor, None)?;
                            self.expect_colon_after_key()?;
                        }
                        _ => {
                            self.handle_plain_scalar(0, 0, key_anchor, None)?;
                        }
                    }
                } else if trimmed_key.starts_with('*') {
                    // e.g. `*b : *a`: an alias as key
                    self.scanner.advance(cur_indent);
                    let name = self.handle_alias()?;
                    self.push_event(YamlEvent::Alias(
                        name,
                        self.scanner.next_pos,
                    ));
                    // Place the scanner at the `:` after the alias key so
                    // that the common post-key handling applies.
                    self.expect_colon_after_key()?;
                } else if trimmed_key.starts_with('[')
                    || trimmed_key.starts_with('{')
                {
                    // A flow collection as key, e.g. `[a, b]: value`
                    self.scanner.advance(cur_indent);
                    if trimmed_key.starts_with('[') {
                        self.handle_flow_seq(None, None)?;
                    } else {
                        self.handle_flow_map(None, None)?;
                    }
                    self.expect_colon_after_key()?;
                } else if trimmed_key.starts_with('\'')
                    || trimmed_key.starts_with('"')
                {
                    // A quoted scalar as key, e.g. `"foo": 23`
                    self.scanner.advance(cur_indent);
                    self.handle_scalar(0, 0, None, None)?;
                    self.expect_colon_after_key()?;
                } else if trimmed_key.starts_with('!') {
                    // A tagged key, e.g. `!!str : value` (empty tagged
                    // scalar) or `!foo key : value`.
                    // The key content (or the `:` separator) must sit
                    // on the tag's own line; a tag alone (`!!map` with
                    // the content on the next line) is an error.
                    let tag_token =
                        trimmed_key.split([' ', '\t']).next().unwrap_or("");
                    let after_tag = trimmed_key[tag_token.len()..]
                        .trim_start_matches([' ', '\t'])
                        .split('#')
                        .next()
                        .unwrap_or("")
                        .trim_end();
                    if after_tag.is_empty() {
                        return Err(Error::new(
                            ErrorKind::InvalidImplicitKey,
                            format!(
                                "A tagged mapping key must have content or a \
                                 ':' on the same line, but got: \
                                 {trimmed_key:?}"
                            ),
                            self.scanner.next_pos,
                            self.scanner.next_pos,
                        ));
                    }
                    self.scanner.advance(cur_indent);
                    let key_tag = self.handle_tag()?;
                    // The key content (or the `:` separator) must sit
                    // on the tag's own line; a line break right after
                    // the tag is an error (e.g. `!!map\n  a: b`).
                    while matches!(
                        self.scanner.peek_char(),
                        Some(' ') | Some('\t')
                    ) {
                        self.scanner.next_char();
                    }
                    if self.scanner.peek_char() == Some('&') {
                        // A tagged and anchored key, e.g.
                        // `!!str &a "foo": value`.
                        let key_anchor = Some(self.handle_anchor()?);
                        self.scanner.skip_flow_separation();
                        if self.scanner.peek_char() == Some(':') {
                            let pos = self.scanner.next_pos;
                            self.push_event(YamlEvent::Scalar(
                                key_anchor,
                                key_tag,
                                String::new(),
                                YamlScalarStyle::Plain,
                                pos,
                                pos,
                            ));
                            self.expect_colon_after_key()?;
                        } else if matches!(
                            self.scanner.peek_char(),
                            Some('\'') | Some('"')
                        ) {
                            self.handle_scalar(0, 0, key_anchor, key_tag)?;
                            self.expect_colon_after_key()?;
                        } else {
                            self.handle_plain_scalar(
                                0, 0, key_anchor, key_tag,
                            )?;
                        }
                    } else if self.scanner.peek_char() == Some(':') {
                        let pos = self.scanner.next_pos;
                        self.push_event(YamlEvent::Scalar(
                            None,
                            key_tag,
                            String::new(),
                            YamlScalarStyle::Plain,
                            pos,
                            pos,
                        ));
                        self.expect_colon_after_key()?;
                    } else {
                        self.handle_plain_scalar(0, 0, None, key_tag)?;
                    }
                } else {
                    self.handle_plain_scalar(
                        desired_indent_count,
                        desired_indent_count,
                        None,
                        None,
                    )?;
                }
                // An implicit key must not span more than 1024 Unicode
                // characters (YAML 1.2.2 SPEC, 8.2.2, production [193],
                // via [154]/[155]); the leading indentation is not part
                // of the key. Explicit and empty key entries `continue`
                // before this point.
                self.check_implicit_key_length(
                    self.consumed_chars_since(key_span_start_remains)
                        .saturating_sub(cur_indent),
                )?;
                let Some(line) = self.scanner.peek_line() else {
                    continue;
                };
                self.pop_state();
                self.push_state(YamlState::InBlockMapValue);
                let trimmed_line = line.trim_end_matches(' ');
                // TODO: Handle comment after `:`
                if trimmed_line.ends_with(":") && !line.contains(": ") {
                    self.scanner.next_line();
                    self.skip_comment_and_empty_lines();
                    if let Some(next_line) = self.scanner.peek_line() {
                        let next_line_indent_count =
                            next_line.chars().take_while(|c| *c == ' ').count();
                        let next_trimmed =
                            next_line.trim_start_matches([' ', '\t']);
                        let is_seq = next_trimmed == "-"
                            || next_trimmed.starts_with("- ");
                        // The value must be indented deeper than the
                        // key, except for a zero-indented block
                        // sequence (YAML 1.2.2 SPEC, 8.2.2), e.g.
                        // `seq:\n&anchor` is an error but `seq:\n- a`
                        // is a valid zero-indented sequence.
                        if next_line_indent_count < desired_indent_count
                            || (next_line_indent_count == desired_indent_count
                                && !is_seq)
                        {
                            // The value of this entry is empty: the
                            // next line is either a sibling key at the
                            // same indentation (`a:\nb: 1`) or a dedent
                            // closing this block. Emit the empty value
                            // and leave the line for the outer loop.
                            self.push_event(YamlEvent::Scalar(
                                None,
                                None,
                                String::new(),
                                YamlScalarStyle::Plain,
                                self.scanner.done_pos,
                                self.scanner.done_pos,
                            ));
                            self.pop_state();
                            // Back to key mode for the next iteration.
                            self.push_state(YamlState::InBlockMapKey);
                            continue;
                        } else {
                            value_first_indent_count = next_line_indent_count;
                            value_rest_indent_count = next_line_indent_count;
                        }
                    } else {
                        // No next line after ':\n', so empty value
                        self.push_event(YamlEvent::Scalar(
                            None,
                            None,
                            String::new(),
                            YamlScalarStyle::Plain,
                            self.scanner.done_pos,
                            self.scanner.done_pos,
                        ));
                        break;
                    }
                } else if line.contains(": ") || line.contains(":\t") {
                    self.scanner.advance_offset(2);
                    // A tab right after the `:` is part of the value
                    // separation; validate it like any other block
                    // indicator separation.
                    self.skip_block_indicator_separation(false)?;
                    // Node properties of a same-line value, e.g.
                    // `a: &anchor`
                    while let Some(property_line) = self.scanner.peek_line() {
                        let property_trimmed =
                            property_line.trim_start_matches(' ');
                        let property_indent = property_line
                            .chars()
                            .take_while(|c| *c == ' ')
                            .count();
                        // A property on a new line must be indented
                        // deeper than the mapping; a line at the same
                        // indentation is a sibling key (e.g.
                        // `key: &x\n!!map`).
                        if self.scanner.done_pos.line
                            != self.scanner.next_pos.line
                            && property_indent <= desired_indent_count
                        {
                            break;
                        }
                        if property_trimmed.starts_with('&')
                            && value_anchor.is_none()
                        {
                            self.scanner.advance(property_indent);
                            value_anchor = Some(self.handle_anchor()?);
                        } else if property_trimmed.starts_with('!')
                            && value_tag.is_none()
                        {
                            self.scanner.advance(property_indent);
                            value_tag = self.handle_tag()?;
                        } else {
                            break;
                        }
                    }
                    if (value_anchor.is_some() || value_tag.is_some())
                        && self.value_has_no_content(desired_indent_count)
                    {
                        // e.g. `a: &anchor\nb: *anchor`: the node
                        // properties decorate an empty value node.
                        self.push_event(YamlEvent::Scalar(
                            value_anchor,
                            value_tag,
                            String::new(),
                            YamlScalarStyle::Plain,
                            self.scanner.done_pos,
                            self.scanner.done_pos,
                        ));
                        self.pop_state();
                        // Back to key mode for the next iteration.
                        self.push_state(YamlState::InBlockMapKey);
                        continue;
                    }
                    // An inline comment after `: ` (or after same-line
                    // node properties) ends the line: the value may only
                    // sit on the following lines, indented deeper than
                    // the key; a sibling key leaves the value empty.
                    // The space skip must not cross a line break (node
                    // properties may have ended at a line break, in
                    // which case the next line's indentation is
                    // significant).
                    if self.scanner.done_pos.line == self.scanner.next_pos.line
                    {
                        while matches!(
                            self.scanner.peek_char(),
                            Some(' ') | Some('\t')
                        ) {
                            self.scanner.next_char();
                        }
                    }
                    if self.scanner.done_pos.line == self.scanner.next_pos.line
                        && self.scanner.peek_char() == Some('#')
                    {
                        self.scanner.advance_till_linebreak();
                        self.skip_comment_and_empty_lines();
                        if let Some(next_line) = self.scanner.peek_line() {
                            let next_line_indent_count = next_line
                                .chars()
                                .take_while(|c| *c == ' ')
                                .count();
                            let next_trimmed =
                                next_line.trim_start_matches([' ', '\t']);
                            let is_seq = next_trimmed == "-"
                                || next_trimmed.starts_with("- ");
                            if next_line_indent_count < desired_indent_count
                                || (next_line_indent_count
                                    == desired_indent_count
                                    && !is_seq)
                            {
                                self.push_event(YamlEvent::Scalar(
                                    value_anchor,
                                    value_tag,
                                    String::new(),
                                    YamlScalarStyle::Plain,
                                    self.scanner.done_pos,
                                    self.scanner.done_pos,
                                ));
                                self.pop_state();
                                // Back to key mode for the next iteration.
                                self.push_state(YamlState::InBlockMapKey);
                                continue;
                            }
                            value_first_indent_count = next_line_indent_count;
                            value_rest_indent_count = next_line_indent_count;
                        } else {
                            self.push_event(YamlEvent::Scalar(
                                value_anchor,
                                value_tag,
                                String::new(),
                                YamlScalarStyle::Plain,
                                self.scanner.done_pos,
                                self.scanner.done_pos,
                            ));
                            break;
                        }
                    } else if self.scanner.done_pos.line
                        != self.scanner.next_pos.line
                    {
                        // The node properties decorate a node whose
                        // content sits on the following lines (e.g.
                        // `a: !B\n  - 1`); re-derive the content
                        // indentation from the first content line.
                        self.skip_comment_and_empty_lines();
                        if let Some(content_line) = self.scanner.peek_line() {
                            value_first_indent_count = content_line
                                .chars()
                                .take_while(|c| *c == ' ')
                                .count();
                            value_rest_indent_count = value_first_indent_count;
                        } else {
                            value_first_indent_count = 0;
                            value_rest_indent_count = rest_indent_count + 1;
                        }
                    } else {
                        // A value on the same line as the key (e.g.
                        // `a: value`): continuation lines only need to
                        // be indented more than the mapping's own key
                        // indentation (`rest_indent_count`), not as
                        // much as the first content character.
                        value_first_indent_count = 0;
                        value_rest_indent_count = rest_indent_count + 1;
                    }
                } else if trimmed_line.is_empty() {
                    self.scanner.next_line();
                } else {
                    return Err(Error::new(
                        ErrorKind::Bug,
                        format!(
                            "Expecting ending with : or contains ': ', but \
                             got {}",
                            line
                        ),
                        self.scanner.done_pos,
                        self.scanner.done_pos,
                    ));
                }
                self.handle_node(
                    value_first_indent_count,
                    value_rest_indent_count,
                    value_anchor,
                    value_tag,
                )?;
                self.pop_state();
                // Back to key mode for the next iteration.
                self.push_state(YamlState::InBlockMapKey);
            }
            if pre_pos == self.scanner.done_pos {
                return Err(Error::new(
                    ErrorKind::Bug,
                    format!(
                        "handle_block_map(): Dead loop on: {:?}",
                        self.scanner.remains()
                    ),
                    self.scanner.done_pos,
                    self.scanner.done_pos,
                ));
            }
        }

        self.push_event(YamlEvent::MapEnd(self.scanner.done_pos));
        self.truncate_pending_key_props(saved_pending_key_props);
        self.pop_state();
        self.block_indent = saved_block_indent;
        self.map_key_indent = saved_map_key_indent;
        Ok(())
    }

    /// Check whether the value node carrying node properties (anchor or
    /// tag) is empty, e.g.
    ///     a: &anchor
    ///     b: *anchor
    /// The value is empty when nothing follows the node properties on the
    /// same line and the next content line is not indented deeper than
    /// the key.
    fn value_has_no_content(&self, key_indent_count: usize) -> bool {
        let mut remains = self.scanner.remains();
        if self.scanner.done_pos.line == self.scanner.next_pos.line {
            // Node properties ended mid-line: check the remains of this
            // line first.
            let rest_of_line =
                remains.split(['\n', '\r']).next().unwrap_or_default();
            let trimmed = rest_of_line.trim_start_matches(' ');
            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                return false;
            }
            let Some(offset) = remains.find(['\n', '\r']) else {
                return true;
            };
            remains = &remains[offset + 1..];
        }
        for line in remains.split(['\n', '\r']) {
            let trimmed = line.trim_start_matches([' ', '\t']);
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let indent = line.chars().take_while(|c| *c == ' ').count();
            // A zero-indented block sequence is still valid content
            // (e.g. `sequence: !!seq\n- entry`).
            let is_zero_indented_seq = indent == key_indent_count
                && (trimmed == "-" || trimmed.starts_with("- "));
            return indent <= key_indent_count && !is_zero_indented_seq;
        }
        true
    }

    /// Parse the key node of an explicit mapping entry (`? key`).
    /// `indicator_line` is the line of the `?` indicator itself; the
    /// caller may have consumed the line break after a lone `?` before
    /// calling, so the key's line must be derived from it.
    fn handle_explicit_key(
        &mut self,
        indicator_line: usize,
    ) -> Result<(), Error> {
        log::trace!(
            "handle_explicit_key starts at {:?}",
            self.scanner.remains()
        );
        let mut anchor = None;
        let mut tag = None;
        // The key content (and any node properties) must sit on the
        // same line as the `?` indicator. The caller may already have
        // consumed the line break after a lone `?`, so compare against
        // the indicator's line instead of the current position, and
        // only consume separation spaces while still on that line.
        loop {
            let on_indicator_line =
                self.scanner.next_pos.line == indicator_line;
            match self.scanner.peek_char() {
                Some(' ') | Some('\t') if on_indicator_line => {
                    self.scanner.next_char();
                }
                Some('&') if on_indicator_line && anchor.is_none() => {
                    anchor = Some(self.handle_anchor()?);
                }
                Some('!') if on_indicator_line && tag.is_none() => {
                    tag = self.handle_tag()?;
                }
                _ => break,
            }
        }
        let same_line = self.scanner.next_pos.line == indicator_line;
        if !same_line {
            // The key may still be a block node on the following lines
            // (e.g. a zero-indented block sequence after a lone `?`,
            // `?\n- a\n- b`). The sequence may sit at the mapping's own
            // indentation; any other node must be deeper. The caller
            // positioned the scanner at the start of the next content
            // line. A `: ` line is the entry's explicit value, not a
            // key node.
            let map_indent = self.block_indent.unwrap_or(0);
            let next_line = self
                .scanner
                .remains()
                .split(['\n', '\r'])
                .next()
                .unwrap_or_default();
            let next_trimmed = next_line.trim_start_matches([' ', '\t']);
            let next_indent =
                next_line.chars().take_while(|c| *c == ' ').count();
            let is_seq = next_trimmed == "-" || next_trimmed.starts_with("- ");
            let is_value_line = next_trimmed == ":"
                || next_trimmed.starts_with(": ")
                || next_trimmed.starts_with(":\t")
                || next_trimmed.starts_with(":#");
            if !next_trimmed.is_empty() && !is_value_line {
                if is_seq && next_indent >= map_indent {
                    self.handle_block_seq(next_indent, anchor, tag)?;
                    return Ok(());
                }
                if next_indent > map_indent {
                    self.handle_node(next_indent, next_indent, anchor, tag)?;
                    return Ok(());
                }
            }
            log::trace!(
                "handle_explicit_key empty, anchor={anchor:?} tag={tag:?}"
            );
            // Empty explicit key.
            self.push_event(YamlEvent::Scalar(
                anchor,
                tag,
                String::new(),
                YamlScalarStyle::Plain,
                self.scanner.done_pos,
                self.scanner.done_pos,
            ));
            return Ok(());
        }
        match (same_line, self.scanner.peek_char()) {
            (_, None) | (_, Some('#')) => {
                log::trace!(
                    "handle_explicit_key empty, anchor={anchor:?} tag={tag:?}"
                );
                // Empty explicit key.
                self.push_event(YamlEvent::Scalar(
                    anchor,
                    tag,
                    String::new(),
                    YamlScalarStyle::Plain,
                    self.scanner.done_pos,
                    self.scanner.done_pos,
                ));
            }
            (false, Some(_)) => {
                // Unreachable: `!same_line` returns above.
                unreachable!();
            }
            (true, Some('\'')) | (true, Some('"')) => {
                self.handle_scalar(0, 0, anchor, tag)?;
            }
            (true, Some('[')) | (true, Some('{')) => {
                // A flow collection as the explicit key; when followed
                // by `:`, it is a compact block mapping key, e.g.
                // `? []: x`.
                let remainder = self.scanner.remains();
                let first_line =
                    remainder.split(['\n', '\r']).next().unwrap_or_default();
                if flow_collection_is_key(first_line) {
                    let key_column =
                        self.scanner.next_pos.column.saturating_sub(1);
                    self.handle_block_map_with_key_props(
                        0,
                        key_column,
                        None,
                        None,
                        Some((anchor, tag)),
                    )?;
                } else if self.scanner.peek_char() == Some('[') {
                    self.handle_flow_seq(anchor, tag)?;
                } else {
                    self.handle_flow_map(anchor, tag)?;
                }
            }
            (true, Some('|')) => {
                self.scanner.advance_till_non_space();
                self.scanner.next_char();
                self.handle_block_scalar(anchor, tag, true)?;
            }
            (true, Some('>')) => {
                self.scanner.advance_till_non_space();
                self.scanner.next_char();
                self.handle_block_scalar(anchor, tag, false)?;
            }
            (true, Some('-')) => {
                // A block sequence as key, e.g. `? - a`: the entries
                // keep the indentation of the dash itself.
                self.handle_block_seq(
                    self.scanner.done_pos.column,
                    anchor,
                    tag,
                )?;
            }
            (true, Some('?'))
                if matches!(
                    self.scanner.remains().chars().nth(1),
                    None | Some(' ')
                        | Some('\t')
                        | Some('\n')
                        | Some('\r')
                        | Some('#')
                ) =>
            {
                // A nested explicit mapping as the key, e.g.
                // `? ? a\n: b`: the nested `?` indicator starts a
                // block mapping whose entries sit at the nested
                // indicator's column (YAML 1.2.2 SPEC, 8.2.2).
                let key_column = self.scanner.next_pos.column.saturating_sub(1);
                self.handle_block_map(0, key_column, anchor, tag)?;
            }
            (true, Some('&')) => {
                // An anchored empty key, e.g. `? &d` (YAML 1.2.2
                // SPEC, 8.2.4).
                let key_anchor = Some(self.handle_anchor()?);
                let pos = self.scanner.next_pos;
                self.push_event(YamlEvent::Scalar(
                    key_anchor,
                    tag,
                    String::new(),
                    YamlScalarStyle::Plain,
                    pos,
                    pos,
                ));
            }
            (true, Some(_)) => {
                // A plain-scalar key on the `?` line; when the content
                // looks like a mapping (`? earth: blue`, `? : x`), the
                // key is a compact block mapping.
                let key_content =
                    self.scanner.remains().trim_start_matches([' ', '\t']);
                let key_first_line =
                    key_content.split(['\n', '\r']).next().unwrap_or_default();
                // An inline comment is not part of the key's structure
                // (`? a # b: c` is the explicit key `a`, followed by a
                // comment).
                let key_first_line = strip_inline_comment(key_first_line);
                if find_key_value_separator(key_first_line).is_some()
                    || key_first_line.starts_with(':')
                {
                    let key_column =
                        self.scanner.next_pos.column.saturating_sub(1);
                    self.handle_block_map_with_key_props(
                        0,
                        key_column,
                        None,
                        None,
                        Some((anchor, tag)),
                    )?;
                    return Ok(());
                }
                // A plain-scalar key on the `?` line. Unlike an
                // implicit key it does not need a `:`, it simply ends
                // at the line break (or a comment); continuation lines
                // fold in (e.g. `? a\n  true`).
                let start_pos = self.scanner.next_pos;
                let mut key = String::new();
                while let Some(c) = self.scanner.peek_char() {
                    let next_is_separation = matches!(
                        self.scanner.remains().chars().nth(1),
                        None | Some(' ') | Some('\t') | Some('\n') | Some('\r')
                    );
                    match c {
                        '\n' | '\r' => break,
                        '#' if key.ends_with(' ') || key.is_empty() => break,
                        ':' if next_is_separation => break,
                        _ => {
                            self.scanner.next_char();
                            key.push(c);
                        }
                    }
                }
                let floor = self.block_indent.unwrap_or(0) + 1;
                // The remainder of the first key line after the scalar
                // is either an inline comment, nothing, or a `: ` value
                // (e.g. `? : x`); in the latter case it must be left
                // for the explicit-value handling.
                let remainder = self.scanner.remains();
                let remainder_trimmed =
                    remainder.trim_start_matches([' ', '\t']);
                let ends_with_comment = remainder_trimmed.starts_with('#');
                let is_value_remainder = remainder_trimmed.starts_with(':');
                if !is_value_remainder {
                    // Skip an inline comment and the line break, then
                    // fold in any continuation lines.
                    if ends_with_comment || remainder_trimmed.is_empty() {
                        while !matches!(
                            self.scanner.peek_char(),
                            None | Some('\n') | Some('\r')
                        ) {
                            self.scanner.next_char();
                        }
                    }
                    self.scanner.next_char(); // '\n' or '\r'
                    if self.scanner.peek_char() == Some('\n') {
                        self.scanner.next_char(); // '\r\n'
                    }
                }
                while let Some(next_line) = self.scanner.peek_line() {
                    let next_trimmed = next_line.trim_start_matches(' ');
                    let next_indent =
                        next_line.chars().take_while(|c| *c == ' ').count();
                    let is_value_line = next_trimmed.starts_with(':')
                        && (next_trimmed == ":"
                            || next_trimmed.starts_with(": ")
                            || next_trimmed.starts_with(":\t")
                            || next_trimmed.starts_with(":#"));
                    if is_value_line
                        || next_indent < floor
                        || next_trimmed.is_empty()
                        || next_trimmed.starts_with('#')
                        || is_document_start_marker(next_line)
                        || is_document_end_marker(next_line)
                    {
                        break;
                    }
                    self.scanner.next_line();
                    let content = next_line.trim_matches([' ', '\t']);
                    if !content.is_empty() {
                        key.push(' ');
                        key.push_str(content);
                    }
                }
                let key = key.trim_end_matches([' ', '\t', ':']).to_string();
                self.push_event(YamlEvent::Scalar(
                    anchor,
                    tag,
                    key,
                    YamlScalarStyle::Plain,
                    start_pos,
                    self.scanner.done_pos,
                ));
            }
        }
        Ok(())
    }

    /// Parse the value of an explicit mapping entry, with the scanner
    /// positioned right after the `:`.
    fn parse_explicit_value_after_colon(&mut self) -> Result<(), Error> {
        // Skip same-line separation (validating tabs) and an inline
        // comment, e.g. `: # comment`.
        self.skip_block_indicator_separation(false)?;
        if self.scanner.peek_char() == Some('#') {
            // Consume the inline comment but leave the line break for
            // the lookahead below.
            while !matches!(
                self.scanner.peek_char(),
                None | Some('\n') | Some('\r')
            ) {
                self.scanner.next_char();
            }
        }
        // `:` followed directly by a line break: the value is empty
        // unless content follows on the next lines (at a deeper
        // indentation, or a zero-indented block sequence).
        if matches!(self.scanner.peek_char(), None | Some('\n') | Some('\r')) {
            let map_indent = self.block_indent.unwrap_or(0);
            let mut rest = self.scanner.remains();
            let mut next_indent: Option<usize> = None;
            let mut is_seq = false;
            loop {
                let line = rest
                    .split_once(['\n', '\r'])
                    .map(|(s, _)| s)
                    .unwrap_or(rest);
                let trimmed = line.trim_start_matches([' ', '\t']);
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    match rest.find(['\n', '\r']) {
                        Some(i) => {
                            rest = &rest[i + 1..];
                            if rest.starts_with('\n') {
                                rest = &rest[1..];
                            }
                        }
                        None => break,
                    }
                    continue;
                }
                next_indent =
                    Some(line.chars().take_while(|c| *c == ' ').count());
                is_seq = trimmed == "-" || trimmed.starts_with("- ");
                break;
            }
            let pos = self.scanner.next_pos;
            match next_indent {
                Some(indent) if is_seq && indent >= map_indent => {
                    self.scanner.next_line();
                    self.skip_comment_and_empty_lines();
                    self.handle_block_seq(indent, None, None)?;
                }
                Some(indent) if indent > map_indent => {
                    self.scanner.next_line();
                    self.skip_comment_and_empty_lines();
                    self.handle_node(indent, indent, None, None)?;
                }
                _ => {
                    self.push_event(YamlEvent::Scalar(
                        None,
                        None,
                        String::new(),
                        YamlScalarStyle::Plain,
                        pos,
                        pos,
                    ));
                }
            }
            return Ok(());
        }
        self.parse_explicit_value()
    }

    /// Parse the value node of an explicit mapping entry after its `:`.
    fn parse_explicit_value(&mut self) -> Result<(), Error> {
        let saved = self.in_explicit_value;
        self.in_explicit_value = true;
        let result = (|| {
            match self.scanner.peek_char() {
                Some('-') => {
                    // A block sequence value on the `:` line, e.g.
                    // `: - one` (YAML 1.2.2 SPEC, 8.2.1): the entries
                    // keep the indentation of the dash itself.
                    self.handle_block_seq(
                        self.scanner.done_pos.column,
                        None,
                        None,
                    )?;
                }
                _ => {
                    self.handle_node(
                        0,
                        self.scanner.done_pos.column,
                        None,
                        None,
                    )?;
                }
            }
            Ok(())
        })();
        self.in_explicit_value = saved;
        result
    }

    /// Place the scanner at the `:` following a non-scalar mapping key
    /// (alias or flow collection).
    fn expect_colon_after_key(&mut self) -> Result<(), Error> {
        while self.scanner.peek_char() == Some(' ') {
            self.scanner.next_char();
        }
        if self.scanner.peek_char() != Some(':') {
            return Err(Error::new(
                ErrorKind::InvalidImplicitKey,
                format!(
                    "Expecting ':' after the mapping key, but got {:?}",
                    self.scanner.remains()
                ),
                self.scanner.done_pos,
                self.scanner.done_pos,
            ));
        }
        Ok(())
    }

    /// Consume the scanner till a flow map is finished and insert the
    /// parsed events. The scanner must stay at `{`.
    ///
    /// YAML 1.2.2 SPEC, 7.4.2. Flow Mappings.
    pub(crate) fn handle_flow_map(
        &mut self,
        anchor: Option<String>,
        tag: Option<String>,
    ) -> Result<(), Error> {
        let start_pos = self.scanner.next_pos;
        self.scanner.next_char();
        self.push_event(YamlEvent::MapStart(
            anchor,
            tag,
            YamlCollectionStyle::Flow,
            start_pos,
        ));
        self.push_state(YamlState::InFlowMapKey);
        let flow_start_line = self.scanner.done_pos.line;
        self.scanner.skip_flow_separation();
        if self.scanner.peek_char() == Some('}') {
            self.scanner.next_char();
        } else {
            loop {
                // Key: the next flow line must not start with a tab
                // followed by content or a document marker.
                if let Some(line) =
                    self.scanner.remains().split(['\n', '\r']).nth(1)
                {
                    let trimmed = line.trim_start_matches([' ', '\t']);
                    // Only column-0 document markers are forbidden;
                    // indented markers are ordinary flow content
                    // (YAML 1.2.2 SPEC, production [206]).
                    if (line.starts_with('\t') && !trimmed.is_empty())
                        || crate::parser::starts_with_document_marker_token(
                            line,
                        )
                    {
                        return Err(Error::new(
                            ErrorKind::InvalidStartOfToken,
                            format!(
                                "A flow collection line may not start with a \
                                 tab or a document marker: {line}"
                            ),
                            self.scanner.next_pos,
                            self.scanner.next_pos,
                        ));
                    }
                }
                self.scanner.skip_flow_separation();
                self.check_flow_entry_indentation(flow_start_line)?;
                let key_start_remains = self.scanner.remains();
                let mut implicit_key = true;
                match self.scanner.peek_char() {
                    Some(':') => {
                        // Empty key, e.g. `{: value}`
                        let pos = self.scanner.next_pos;
                        self.push_event(YamlEvent::Scalar(
                            None,
                            None,
                            String::new(),
                            YamlScalarStyle::Plain,
                            pos,
                            pos,
                        ));
                    }
                    Some('?')
                        if matches!(
                            self.scanner.remains().chars().nth(1),
                            None | Some(' ')
                                | Some('\t')
                                | Some('\n')
                                | Some('\r')
                                | Some('#')
                        ) =>
                    {
                        // Explicit key, e.g. `{? key : value}`; a `?`
                        // followed directly by content (`{?foo: bar}`)
                        // is a plain scalar key. Explicit keys are not
                        // subject to the implicit-key length limit.
                        implicit_key = false;
                        self.scanner.next_char();
                        self.scanner.skip_flow_separation();
                        if self.scanner.peek_char() == Some(':') {
                            let pos = self.scanner.next_pos;
                            self.push_event(YamlEvent::Scalar(
                                None,
                                None,
                                String::new(),
                                YamlScalarStyle::Plain,
                                pos,
                                pos,
                            ));
                        } else {
                            self.handle_flow_node()?;
                        }
                    }
                    Some(',') => {
                        // YAML 1.2.2 SPEC, 7.4.2: every flow mapping
                        // entry starts with a `?` indicator, a key node
                        // or a `:` (empty key); a bare `,` starts no
                        // entry at all.
                        return Err(Error::new(
                            ErrorKind::UnfinishedMapIndicator,
                            "A flow mapping entry may not start with ','"
                                .to_string(),
                            self.scanner.next_pos,
                            self.scanner.next_pos,
                        ));
                    }
                    _ => {
                        self.handle_flow_node()?;
                    }
                }
                self.scanner.skip_flow_separation();
                // Value
                if self.scanner.peek_char() == Some(':') {
                    // An implicit key must not span more than 1024
                    // Unicode characters (YAML 1.2.2 SPEC, 7.4.2,
                    // productions [154]/[155]).
                    if implicit_key {
                        self.check_implicit_key_length(
                            self.consumed_chars_since(key_start_remains),
                        )?;
                    }
                    self.scanner.next_char();
                    self.scanner.skip_flow_separation();
                    self.handle_flow_node()?;
                } else {
                    // Omitted value, e.g. `{a}` or `{http://foo.com}`
                    let pos = self.scanner.next_pos;
                    self.push_event(YamlEvent::Scalar(
                        None,
                        None,
                        String::new(),
                        YamlScalarStyle::Plain,
                        pos,
                        pos,
                    ));
                }
                self.scanner.skip_flow_separation();
                match self.scanner.peek_char() {
                    Some(',') => {
                        self.scanner.next_char();
                        // A comment directly after the comma (without a
                        // separation space) is an error.
                        if self.scanner.peek_char() == Some('#') {
                            return Err(
                                Error::new(
                                    ErrorKind::AmbiguityPlainScalar,
                                    "Comment must be preceded by a space \
                                     after                                  \
                                     ',' in a flow mapping"
                                        .to_string(),
                                    self.scanner.next_pos,
                                    self.scanner.next_pos,
                                ),
                            );
                        }
                        self.scanner.skip_flow_separation();
                        // A trailing comma before '}' is tolerated in
                        // flow mappings.
                        if self.scanner.peek_char() == Some('}') {
                            self.scanner.next_char();
                            break;
                        }
                        if self.scanner.peek_char() == Some(',') {
                            return Err(Error::new(
                                ErrorKind::UnfinishedMapIndicator,
                                format!(
                                    "Expecting a key after ',' in flow \
                                     mapping, but got: {:?}",
                                    self.scanner.remains()
                                ),
                                self.scanner.next_pos,
                                self.scanner.next_pos,
                            ));
                        }
                    }
                    Some('}') => {
                        self.scanner.next_char();
                        break;
                    }
                    Some(c) => {
                        return Err(Error::new(
                            ErrorKind::UnfinishedMapIndicator,
                            format!(
                                "Expecting ',' or '}}' in flow mapping, but \
                                 got '{c}'"
                            ),
                            self.scanner.next_pos,
                            self.scanner.next_pos,
                        ));
                    }
                    None => {
                        return Err(Error::new(
                            ErrorKind::UnfinishedMapIndicator,
                            "Unfinished flow mapping".to_string(),
                            self.scanner.next_pos,
                            self.scanner.next_pos,
                        ));
                    }
                }
            }
        }
        self.push_event(YamlEvent::MapEnd(self.scanner.done_pos));
        self.pop_state();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::hash_map::DefaultHasher, hash::Hasher};

    use super::Mapping;
    use crate::Value;

    fn key(s: &str) -> Value {
        Value::from(s)
    }

    fn entries(map: &Mapping) -> Vec<(String, String)> {
        map.iter()
            .map(|(k, v)| {
                (
                    k.as_str().unwrap().to_string(),
                    v.as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    #[test]
    fn insertion_order_duplicate_updates_and_pop() {
        let mut map = Mapping::new();
        map.insert(key("a"), key("1"));
        map.insert(key("b"), key("2"));
        map.insert(key("c"), key("3"));

        // Re-inserting an existing key updates the value in place.
        map.insert(key("a"), key("10"));
        assert_eq!(map.len(), 3);
        assert!(map.contains_key(&key("a")));
        assert_eq!(map.get(&key("a")).unwrap().as_str().unwrap(), "10");
        assert!(map.get(&key("missing")).is_none());
        assert_eq!(
            entries(&map),
            vec![
                ("a".to_string(), "10".to_string()),
                ("b".to_string(), "2".to_string()),
                ("c".to_string(), "3".to_string()),
            ]
        );

        // `pop()` removes from the end (last inserted entry first).
        assert_eq!(map.pop().unwrap().0.as_str().unwrap(), "c");
        assert_eq!(map.pop().unwrap().0.as_str().unwrap(), "b");
        assert_eq!(map.pop().unwrap().0.as_str().unwrap(), "a");
        assert!(map.pop().is_none());
        assert!(map.is_empty());
    }

    #[test]
    fn equality_and_hash_ignore_order() {
        let mut first = Mapping::new();
        first.insert(key("a"), key("1"));
        first.insert(key("b"), key("2"));

        let mut second = Mapping::new();
        second.insert(key("b"), key("2"));
        second.insert(key("a"), key("1"));

        assert_eq!(first, second);
        let mut h1 = DefaultHasher::new();
        let mut h2 = DefaultHasher::new();
        std::hash::Hash::hash(&first, &mut h1);
        std::hash::Hash::hash(&second, &mut h2);
        assert_eq!(h1.finish(), h2.finish());

        let mut different = Mapping::new();
        different.insert(key("a"), key("1"));
        different.insert(key("b"), key("3"));
        assert_ne!(first, different);

        // The debug output preserves insertion order.
        let debug = format!("{first:?}");
        assert!(debug.starts_with("Mapping({"), "{debug}");
        assert!(debug.find("\"a\"").unwrap() < debug.find("\"b\"").unwrap());
    }

    #[test]
    fn clone_is_independent() {
        let mut original = Mapping::new();
        original.insert(key("a"), key("1"));
        original.insert(key("b"), key("2"));
        let clone = original.clone();
        assert_eq!(original, clone);
        assert_eq!(clone.get(&key("a")).unwrap().as_str().unwrap(), "1");

        original.pop();
        original.insert(key("c"), key("3"));
        assert_eq!(clone.len(), 2);
        assert!(clone.get(&key("b")).is_some());
        assert!(original.get(&key("b")).is_none());
        assert!(original.get(&key("c")).is_some());
    }

    #[test]
    fn forced_hash_collisions_are_resolved() {
        const HASH: u64 = 7;
        let mut map = Mapping::new();
        map.insert_with_hash(key("a"), key("1"), HASH);
        map.insert_with_hash(key("b"), key("2"), HASH);
        map.insert_with_hash(key("c"), key("3"), HASH);

        // Updating one of the colliding keys keeps its position.
        map.insert_with_hash(key("b"), key("20"), HASH);
        assert_eq!(map.len(), 3);
        for (k, expected) in [("a", "1"), ("b", "20"), ("c", "3")] {
            assert_eq!(
                map.get_with_hash(&key(k), HASH).unwrap().as_str().unwrap(),
                expected
            );
        }
        assert_eq!(
            entries(&map),
            vec![
                ("a".to_string(), "1".to_string()),
                ("b".to_string(), "20".to_string()),
                ("c".to_string(), "3".to_string()),
            ]
        );

        // Popping advances each hash chain head correctly.
        assert_eq!(map.pop_with_hash(HASH).unwrap().0.as_str().unwrap(), "c");
        assert_eq!(
            map.get_with_hash(&key("b"), HASH)
                .unwrap()
                .as_str()
                .unwrap(),
            "20"
        );
        assert_eq!(map.pop_with_hash(HASH).unwrap().0.as_str().unwrap(), "b");
        assert!(map.get_with_hash(&key("b"), HASH).is_none());
        assert_eq!(
            map.get_with_hash(&key("a"), HASH)
                .unwrap()
                .as_str()
                .unwrap(),
            "1"
        );
        assert_eq!(map.pop_with_hash(HASH).unwrap().0.as_str().unwrap(), "a");
        assert!(map.is_empty());
        assert!(map.index.is_empty());
    }
}
