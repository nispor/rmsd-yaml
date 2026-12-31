// SPDX-License-Identifier: Apache-2.0

use std::{cell::Cell, cmp::max, collections::HashMap};

use crate::{
    Error, ErrorKind, YamlEvent, YamlPosition, YamlScalarStyle, YamlScanner,
    YamlState,
};

#[derive(Debug)]
pub(crate) struct YamlParser<'a> {
    pub(crate) scanner: YamlScanner<'a>,
    states: Vec<YamlState>,
    events: Vec<YamlEvent>,
    /// Local captures used when the parser must inspect a complete key
    /// node before deciding whether it belongs to an implicit mapping.
    /// Captures are nested, so replaying an inner capture while an
    /// outer capture is active records the events in the outer one.
    event_captures: Vec<Vec<YamlEvent>>,
    /// Node properties written before an explicit key's compact
    /// mapping (`? &a k: v`) decorate the mapping's first key node,
    /// not the synthetic mapping itself. They are applied as that node
    /// event is emitted rather than by rewriting an earlier event.
    pending_key_props: Vec<(Option<String>, Option<String>)>,
    /// Indentation level of the innermost block collection, or `None`
    /// when the current node is not inside a block collection (e.g. a
    /// top-level document node). Block scalar content indentation is
    /// relative to it (YAML 1.2.2 SPEC, 8.1.1.1).
    pub(crate) block_indent: Option<usize>,
    /// Whether the node currently being parsed is the explicit value of
    /// a mapping entry (`: value`); a compact block mapping is allowed
    /// as an explicit value on the same line, unlike an implicit one
    /// (`a: b: c` is an error).
    pub(crate) in_explicit_value: bool,
    /// Whether the node currently being parsed is the key of an
    /// explicit block-mapping entry. Such keys may span lines and do
    /// not require an implicit `:` terminator.
    pub(crate) in_explicit_key: bool,
    /// The 0-based column of the current block mapping's first key;
    /// subsequent keys must sit at the same column.
    pub(crate) map_key_indent: Option<usize>,
    /// The indentation of the block sequence entries currently being
    /// parsed, once established by the first line-start entry; `None`
    /// while the first entry is still mid-line (a compact entry). Used
    /// to decide whether a deeper-indented `- ` line starts a new
    /// entry or continues a plain scalar.
    pub(crate) seq_entry_indent: Option<usize>,
    /// Tag handle (`!`, `!!`, `!name!`) to prefix mapping declared by
    /// `%TAG` directives, scoped to the current document.
    pub(crate) tag_handles: HashMap<String, String>,
    /// Whether a `%YAML`/`%TAG`/reserved directive was seen since the
    /// last document boundary; used to reject directives that are not
    /// followed by a document.
    saw_directive: bool,
    /// Whether a `%YAML` directive was seen since the last document
    /// boundary; a second `%YAML` for the same document is an error.
    yaml_directive_seen: bool,
    /// Whether the previous document ended with an explicit `...`
    /// marker (or no document has been parsed yet), so a new bare
    /// document may start without another `...`.
    doc_terminated: bool,
    /// Current node nesting depth, incremented by `handle_node()` and
    /// `handle_flow_node()` (the two recursive "parse one more node"
    /// entry points) and checked against `max_depth` to guard against a
    /// stack overflow on pathologically deep input.
    depth: usize,
    /// Maximum value `depth` may reach, configurable via
    /// `YamlParseOption::max_depth`. Defaults to `MAX_NESTING_DEPTH`.
    max_depth: usize,
    /// Cached scanner line whose following line was already validated by
    /// `check_flow_line_start`, so repeated flow entries on the same line
    /// do not rescan the rest of the line.
    flow_line_checked: Cell<Option<usize>>,
    /// Cache for `classify_node_start` when the parser asks for the same
    /// node start twice without moving the scanner (e.g. validating a
    /// mapping value and then dispatching it).
    node_start_cache: Cell<Option<NodeStartCache>>,
}

#[derive(Debug, Clone, Copy)]
struct NodeStartCache {
    offset: usize,
    state: YamlState,
    first_indent_count: usize,
    rest_indent_count: usize,
    result: NodeStart,
}

/// Maximum supported YAML node nesting depth (block or flow). Chosen
/// well below the depth that overflows the stack (observed around
/// 5,000 nested `[` or `- ` indicators) while comfortably fitting any
/// realistic document.
pub(crate) const MAX_NESTING_DEPTH: usize = 128;

/// Maximum length of an implicit key in Unicode characters (YAML
/// 1.2.2 SPEC, productions [154]/[155]). To limit the amount of
/// lookahead required to recognize an implicit key, the `:` indicator
/// must appear at most 1024 Unicode characters beyond the start of the
/// key. Explicit (`? `-prefixed) keys are not subject to this limit.
pub(crate) const MAX_IMPLICIT_KEY_LENGTH: usize = 1024;

/// The structural kind of the node at the scanner position.
///
/// The recursive parser currently dispatches directly on scanner text.
/// Keeping the classification in one helper lets the pull parser use
/// the same precedence and indentation rules while the recursive
/// parser remains the event-parity oracle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum NodeStart {
    BlockSequence {
        indent_count: usize,
    },
    BlockMap {
        first_indent_count: usize,
        rest_indent_count: usize,
        trigger: BlockMapTrigger,
    },
    QuotedScalar,
    PlainScalar,
    Alias,
    FlowSequence,
    FlowMap,
    Properties,
    TabsConsumed,
    Empty,
}

#[derive(Debug)]
pub(crate) enum BlockNodePrefix {
    Content {
        first_indent_count: usize,
        rest_indent_count: usize,
        anchor: Option<String>,
        tag: Option<String>,
        same_line: bool,
        property_start: YamlPosition,
        anchor_was_first: bool,
    },
    Empty {
        anchor: Option<String>,
        tag: Option<String>,
        pos: YamlPosition,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum BlockMapTrigger {
    QuotedKey,
    AliasKey,
    FlowKey,
    Separator,
    ExplicitKey,
    TrailingColon,
}

impl<'a> YamlParser<'a> {
    /// Current state
    pub(crate) fn cur_state(&self) -> &YamlState {
        self.states.last().unwrap_or(&YamlState::EndOfFile)
    }

    /// Reject an implicit key whose span (from its first character to
    /// the `:` value indicator, including any trailing separation)
    /// exceeds [`MAX_IMPLICIT_KEY_LENGTH`] Unicode characters.
    pub(crate) fn check_implicit_key_length(
        &self,
        key_chars: usize,
    ) -> Result<(), Error> {
        if key_chars > MAX_IMPLICIT_KEY_LENGTH {
            return Err(Error::new(
                ErrorKind::InvalidImplicitKey,
                format!(
                    "An implicit key must not span more than {} Unicode \
                     characters, but got {}",
                    MAX_IMPLICIT_KEY_LENGTH, key_chars
                ),
                self.scanner.next_pos,
                self.scanner.next_pos,
            ));
        }
        Ok(())
    }

    /// The number of Unicode characters consumed since
    /// `key_start_remains` was captured via `self.scanner.remains()`,
    /// i.e. the span of the key node just parsed plus any trailing
    /// separation before the `:` indicator.
    pub(crate) fn consumed_chars_since(
        &self,
        key_start_remains: &str,
    ) -> usize {
        let consumed_len =
            key_start_remains.len() - self.scanner.remains().len();
        key_start_remains[..consumed_len].chars().count()
    }

    pub(crate) fn push_event(&mut self, mut event: YamlEvent) {
        match &mut event {
            YamlEvent::Scalar(anchor, tag, ..)
            | YamlEvent::MapStart(anchor, tag, ..)
            | YamlEvent::SequenceStart(anchor, tag, ..) => {
                if let Some((pending_anchor, pending_tag)) =
                    self.pending_key_props.last_mut()
                {
                    *anchor = pending_anchor.take();
                    *tag = pending_tag.take();
                    self.pending_key_props.pop();
                }
            }
            YamlEvent::Alias(..) => {
                // Alias callers reject node properties before reaching
                // here; clear the pending properties defensively.
                self.pending_key_props.pop();
            }
            _ => {}
        }
        log::trace!("Got event {:?}", event);
        if let Some(capture) = self.event_captures.last_mut() {
            capture.push(event);
        } else {
            self.events.push(event);
        }
    }

    /// Start recording emitted events locally instead of appending
    /// them to the document output.
    pub(crate) fn begin_event_capture(&mut self) {
        self.event_captures.push(Vec::new());
    }

    /// Finish the innermost capture and return its events.
    pub(crate) fn end_event_capture(&mut self) -> Vec<YamlEvent> {
        self.event_captures
            .pop()
            .expect("end_event_capture() without begin_event_capture()")
    }

    pub(crate) fn emit_events(&mut self, events: Vec<YamlEvent>) {
        for event in events {
            self.push_event(event);
        }
    }

    pub(crate) fn defer_key_props(
        &mut self,
        anchor: Option<String>,
        tag: Option<String>,
    ) {
        if anchor.is_some() || tag.is_some() {
            self.pending_key_props.push((anchor, tag));
        }
    }

    pub(crate) fn pending_key_props_len(&self) -> usize {
        self.pending_key_props.len()
    }

    pub(crate) fn truncate_pending_key_props(&mut self, len: usize) {
        self.pending_key_props.truncate(len);
    }

    /// Current count of the document events emitted so far.
    pub(crate) fn events_len(&self) -> usize {
        self.events.len()
    }

    /// Take document events emitted since `start`.
    pub(crate) fn take_events_since(&mut self, start: usize) -> Vec<YamlEvent> {
        self.events.drain(start..).collect()
    }

    pub(crate) fn push_state(&mut self, state: YamlState) {
        log::trace!("Push state {:?}", state);
        self.states.push(state);
    }

    pub(crate) fn pop_state(&mut self) {
        let state = self.states.pop();
        log::trace!("Pop state: {:?}", state);
    }

    /// Test-only convenience wrapper for `parse_to_events_with_max_depth`
    /// using the default `MAX_NESTING_DEPTH`; production code goes
    /// through `YamlParseOption` (see `from_str_with_opt`) instead.
    #[cfg(test)]
    pub(crate) fn parse_to_events(
        input: &'a str,
    ) -> Result<Vec<YamlEvent>, Error> {
        Self::parse_to_events_with_max_depth(input, MAX_NESTING_DEPTH)
    }

    /// Strip a single leading UTF-8 BOM (`U+FEFF`, YAML 1.2.2 SPEC,
    /// 2.1.1). `U+FEFF` appearing anywhere else remains ordinary
    /// content (`str::strip_prefix` only removes a leading occurrence).
    pub(crate) fn strip_bom(input: &str) -> &str {
        input.strip_prefix('\u{feff}').unwrap_or(input)
    }

    /// Build a parser resuming at
    /// `start_line` and with the previous document's termination state.
    pub(crate) fn new_validated(
        input: &'a str,
        max_depth: usize,
        doc_terminated: bool,
        start_line: usize,
    ) -> Self {
        Self {
            scanner: YamlScanner::new_at(input, start_line),
            states: Vec::new(),
            events: Vec::new(),
            event_captures: Vec::new(),
            pending_key_props: Vec::new(),
            block_indent: None,
            in_explicit_value: false,
            in_explicit_key: false,
            map_key_indent: None,
            seq_entry_indent: None,
            tag_handles: HashMap::new(),
            saw_directive: false,
            yaml_directive_seen: false,
            doc_terminated,
            depth: 0,
            max_depth,
            flow_line_checked: Cell::new(None),
            node_start_cache: Cell::new(None),
        }
    }

    /// Build a parser for a stream, validating the input and applying
    /// the configurable nesting limit.
    #[cfg(test)]
    pub(crate) fn new_with_max_depth(
        input: &'a str,
        max_depth: usize,
    ) -> Result<Self, Error> {
        let input = Self::strip_bom(input);
        Ok(Self::new_validated(input, max_depth, true, 1))
    }

    /// Byte offset of the scanner in the input slice it was created
    /// with.
    pub(crate) fn offset(&self) -> usize {
        self.scanner.offset()
    }

    pub(crate) fn take_invalid_char_error(&mut self) -> Result<(), Error> {
        self.scanner.take_invalid_char_error()
    }

    /// Current 1-based line, used to resume error positions when a
    /// stream is parsed one document at a time.
    pub(crate) fn current_line(&self) -> usize {
        self.scanner.next_pos.line
    }

    /// Whether the just-parsed document was explicitly terminated.
    pub(crate) fn is_doc_terminated(&self) -> bool {
        self.doc_terminated
    }

    pub(crate) fn reset_document_flags(&mut self) {
        self.saw_directive = false;
        self.yaml_directive_seen = false;
    }

    pub(crate) fn max_depth(&self) -> usize {
        self.max_depth
    }

    pub(crate) fn new_streaming_at(
        input: &'a str,
        max_depth: usize,
        start_line: usize,
    ) -> Self {
        let input = Self::strip_bom(input);
        Self::new_validated(input, max_depth, true, start_line)
    }

    pub(crate) fn drain_events_reversed_into(
        &mut self,
        target: &mut Vec<YamlEvent>,
    ) {
        while let Some(event) = self.events.pop() {
            target.push(event);
        }
    }

    /// Like [`Self::parse_to_events`], but nodes nested deeper than
    /// `max_depth` are rejected instead of the default
    /// `MAX_NESTING_DEPTH`. Backs `YamlParseOption::max_depth`.
    #[cfg(test)]
    pub(crate) fn parse_to_events_with_max_depth(
        input: &'a str,
        max_depth: usize,
    ) -> Result<Vec<YamlEvent>, Error> {
        let mut parser = Self::new_with_max_depth(input, max_depth)?;
        let mut events = vec![YamlEvent::StreamStart];
        while let Some(mut document) = parser.next_document()? {
            events.append(&mut document);
        }
        events.push(YamlEvent::StreamEnd);
        for event in &events {
            log::trace!("{:?}", event);
        }

        Ok(events)
    }

    /// Parse the next document and return its events, starting with
    /// `DocumentStart` and ending with `DocumentEnd`. Returns `None`
    /// once the stream has no more documents.
    ///
    /// Parsing one document per call is what makes the public
    /// multi-document parser lazy: a
    /// later malformed document does not prevent an earlier one from
    /// being used, and no whole-stream event vector is retained.
    pub(crate) fn next_document(
        &mut self,
    ) -> Result<Option<Vec<YamlEvent>>, Error> {
        let event_start = self.events_len();
        log::trace!("next_document {:?}", self.scanner.remains());
        if !self.prepare_document()? {
            self.take_invalid_char_error()?;
            return Ok(None);
        }
        self.handle_node(0, 0, None, None)?;
        self.saw_directive = false;
        self.yaml_directive_seen = false;
        self.finish_document()?;
        self.take_invalid_char_error()?;
        Ok(Some(self.take_events_since(event_start)))
    }

    /// Consume stream separation and emit the next `DocumentStart`.
    /// Returns `false` at the end of the stream.
    pub(crate) fn prepare_document(&mut self) -> Result<bool, Error> {
        loop {
            let Some(line) = self.scanner.peek_line() else {
                if self.saw_directive {
                    return Err(Error::new(
                        ErrorKind::InvalidDirective,
                        "Directives must be followed by a document, but the \
                         stream ended without one"
                            .to_string(),
                        self.scanner.done_pos,
                        self.scanner.done_pos,
                    ));
                }
                return Ok(false);
            };
            if line.starts_with('\u{feff}') {
                self.scanner.advance(1);
                continue;
            }
            let trimmed = line.trim_start_matches([' ', '\t']);
            if trimmed.is_empty() {
                self.scanner.advance_till_linebreak();
                continue;
            }
            if trimmed.starts_with('#') {
                // Comment lines are ignored at stream level.
                self.scanner.advance_till_linebreak();
                continue;
            }
            if self.doc_terminated
                && line.starts_with('%')
                && self.handle_directive(line)?
            {
                // `%YAML`, `%TAG` or a reserved directive. Directives
                // must sit on a non-indented line (YAML 1.2.2 SPEC,
                // 6.8).
                continue;
            }
            if line == "---" {
                // A document start marker is only recognized at column
                // 0 (YAML 1.2.2 SPEC, 9.1.2); an indented `---` is
                // ordinary content.
                self.push_event(YamlEvent::DocumentStart(
                    true,
                    self.scanner.next_pos,
                ));
                self.scanner.advance_till_linebreak();
                return Ok(true);
            }
            if line.starts_with("--- ") || line.starts_with("---\t") {
                // A block mapping may not start on the same line as the
                // `---` marker (YAML 1.2.2 SPEC, 9.1.2.3), e.g.
                // `--- a: b` or `--- &anchor a: b`.
                let mut rest = line[4..].trim_start_matches([' ', '\t']);
                if rest.starts_with('&') || rest.starts_with('!') {
                    rest = rest
                        .split_once([' ', '\t'])
                        .map(|(_, after)| after.trim_start())
                        .unwrap_or("");
                }
                // A comment after the inline content is not part of the
                // line's structure (`--- a # b: c` is the scalar `a`).
                let rest = strip_inline_comment(rest);
                if !rest.is_empty()
                    && !rest
                        .starts_with(['\'', '"', '[', '{', '*', '|', '>', '-'])
                    && (rest.contains(": ") || rest.ends_with(':'))
                {
                    return Err(Error::new(
                        ErrorKind::InvalidImplicitKey,
                        "A block mapping may not follow the `---` marker on \
                         the same line"
                            .to_string(),
                        self.scanner.next_pos,
                        self.scanner.next_pos,
                    ));
                }
                self.push_event(YamlEvent::DocumentStart(
                    true,
                    self.scanner.next_pos,
                ));
                self.scanner.advance_offset(4);
                return Ok(true);
            }
            if is_document_end_marker(line) {
                if self.saw_directive {
                    return Err(Error::new(
                        ErrorKind::InvalidDirective,
                        "Directives must be followed by a document, but the \
                         stream ends with a document end marker"
                            .to_string(),
                        self.scanner.next_pos,
                        self.scanner.next_pos,
                    ));
                }
                self.scanner.advance_till_linebreak_or_space();
                self.doc_terminated = true;
                self.tag_handles.clear();
                self.saw_directive = false;
                self.yaml_directive_seen = false;
                continue;
            }
            if starts_with_document_marker_token(line) {
                // A `...`/`---` token with trailing content that is not
                // a comment (e.g. `... foo`) is neither a valid marker
                // line nor allowed content (YAML 1.2.2 SPEC,
                // productions [205]/[206]).
                return Err(Error::new(
                    ErrorKind::InvalidStartOfToken,
                    format!(
                        "A document marker line may not contain trailing \
                         content: {line}"
                    ),
                    self.scanner.next_pos,
                    self.scanner.next_pos,
                ));
            }
            if trimmed.starts_with('%') {
                // A directive must start at column 0 (YAML 1.2.2 SPEC,
                // 6.8); an indented `%` cannot start a YAML node
                // either.
                return Err(self.invalid_directive(line));
            }
            if !self.doc_terminated {
                return Err(Error::new(
                    ErrorKind::MissingDocumentEndMarkerBeforeDirective,
                    format!(
                        "Expecting document end marker `...` before new \
                         document content: {line}"
                    ),
                    self.scanner.next_pos,
                    self.scanner.next_pos,
                ));
            }
            if self.saw_directive {
                // A directives document must begin with an explicit
                // `---` marker (YAML 1.2.2 SPEC, production [209]);
                // directives cannot decorate a bare document.
                return Err(Error::new(
                    ErrorKind::InvalidDirective,
                    "Directives must be followed by an explicit document \
                     start marker `---`"
                        .to_string(),
                    self.scanner.next_pos,
                    self.scanner.next_pos,
                ));
            }
            self.push_event(YamlEvent::DocumentStart(
                false,
                self.scanner.next_pos,
            ));
            return Ok(true);
        }
    }

    /// Emit the `DocumentEnd` event after a document's node has been
    /// parsed and leave the scanner at the next document (or EOF).
    pub(crate) fn finish_document(&mut self) -> Result<(), Error> {
        // Comments and empty lines between the node and the document
        // marker belong to neither document.
        loop {
            self.skip_comment_and_empty_lines();
            if let Some(line) = self.scanner.peek_line()
                && line.starts_with('\u{feff}')
            {
                self.scanner.advance(1);
                continue;
            }
            break;
        }
        match self.scanner.peek_line() {
            None => {
                self.push_event(YamlEvent::DocumentEnd(
                    false,
                    self.scanner.done_pos,
                ));
                self.doc_terminated = false;
            }
            Some(line) if is_document_end_marker(line) => {
                let pos = self.scanner.next_pos;
                self.push_event(YamlEvent::DocumentEnd(true, pos));
                self.scanner.advance_till_linebreak_or_space();
                self.doc_terminated = true;
            }
            Some(line)
                if line == "---"
                    || line.starts_with("--- ")
                    || line.starts_with("---\t") =>
            {
                self.push_event(YamlEvent::DocumentEnd(
                    false,
                    self.scanner.done_pos,
                ));
                self.doc_terminated = false;
            }
            Some(line) if starts_with_document_marker_token(line) => {
                return Err(Error::new(
                    ErrorKind::InvalidStartOfToken,
                    format!(
                        "A document marker line may not contain trailing \
                         content: {line}"
                    ),
                    self.scanner.next_pos,
                    self.scanner.next_pos,
                ));
            }
            Some(line)
                if line.starts_with('%')
                    || line
                        .trim_start_matches([' ', '\t'])
                        .starts_with('%') =>
            {
                return Err(self.invalid_directive(line));
            }
            Some(line) => {
                return Err(Error::new(
                    ErrorKind::MissingDocumentEndMarkerBeforeDirective,
                    format!(
                        "Expecting document end marker `...` before new \
                         document content: {line}"
                    ),
                    self.scanner.next_pos,
                    self.scanner.next_pos,
                ));
            }
        }
        self.tag_handles.clear();
        Ok(())
    }

    /// Parse a `%YAML`, `%TAG` or reserved directive line. Returns
    /// `Ok(true)` when the line was a directive and has been consumed.
    fn handle_directive(&mut self, trimmed: &str) -> Result<bool, Error> {
        if let Some(rest) = trimmed.strip_prefix("%YAML") {
            if !rest.starts_with([' ', '\t']) {
                // Not `%YAML `; treat as a reserved directive.
                self.saw_directive = true;
                self.scanner.advance_till_linebreak();
                return Ok(true);
            }
            if self.yaml_directive_seen {
                return Err(self.invalid_directive(trimmed));
            }
            let rest = rest.trim_start_matches([' ', '\t']);
            let version =
                rest.split([' ', '\t']).next().unwrap_or_default().trim();
            let after = rest[version.len().min(rest.len())..].trim_start();
            if version.is_empty() || !is_valid_yaml_version(version) {
                return Err(self.invalid_directive(trimmed));
            }
            // A version 1.2 processor must reject documents declaring a
            // different major version (YAML 1.2.2 SPEC, 6.8.1); a
            // higher minor version (e.g. 1.3) is accepted, as is 1.1.
            let major = version.split('.').next().unwrap_or_default();
            if major != "1" {
                return Err(self.invalid_directive(trimmed));
            }
            if !after.is_empty() && !after.starts_with('#') {
                return Err(self.invalid_directive(trimmed));
            }
            self.saw_directive = true;
            self.yaml_directive_seen = true;
            self.scanner.advance_till_linebreak();
            return Ok(true);
        }
        if let Some(rest) = trimmed.strip_prefix("%TAG") {
            if !rest.starts_with([' ', '\t']) {
                self.saw_directive = true;
                self.scanner.advance_till_linebreak();
                return Ok(true);
            }
            let rest = rest.trim_start_matches([' ', '\t']);
            // An inline comment ends the directive's parameters. A `#`
            // inside the prefix (not preceded by separation) is part of
            // the URI and must be kept (YAML 1.2.2 SPEC, 6.8.2).
            let rest = match find_comment_start(rest) {
                Some(offset) => &rest[..offset],
                None => rest,
            };
            let mut parts = rest.split_whitespace();
            let handle = parts.next().unwrap_or_default();
            let prefix = parts.next().unwrap_or_default();
            if parts.next().is_some()
                || !is_valid_tag_handle(handle)
                || !crate::tag::is_valid_tag_prefix(prefix)
            {
                return Err(self.invalid_directive(trimmed));
            }
            if self.tag_handles.contains_key(handle) {
                return Err(self.invalid_directive(trimmed));
            }
            self.tag_handles
                .insert(handle.to_string(), prefix.to_string());
            self.saw_directive = true;
            self.scanner.advance_till_linebreak();
            return Ok(true);
        }
        if let Some(name) = trimmed.strip_prefix('%') {
            // Reserved directive: ignored with a warning (YAML 1.2.2
            // SPEC, 6.11). A directive still needs a name: the `%`
            // must be followed by at least one non-space character.
            if name.is_empty() || name.starts_with([' ', '\t']) {
                return Err(self.invalid_directive(trimmed));
            }
            self.saw_directive = true;
            self.scanner.advance_till_linebreak();
            return Ok(true);
        }
        Ok(false)
    }

    /// Reject flow-collection lines that start with a tab followed by
    /// content or with a document marker (YAML 1.2.2 SPEC, 7.4;
    /// tabs-in-various-contexts, invalid-document-markers-in-flow-style).
    pub(crate) fn check_flow_line_start(&self) -> Result<(), Error> {
        let current_line = self.scanner.next_pos.line;
        if self.flow_line_checked.get() == Some(current_line) {
            return Ok(());
        }
        self.flow_line_checked.set(Some(current_line));
        if let Some(line) = self.scanner.remains().split(['\n', '\r']).nth(1) {
            let trimmed = line.trim_start_matches([' ', '\t']);
            // Document markers are only forbidden at column 0; an
            // indented `---`/`...` is ordinary flow-scalar content
            // (YAML 1.2.2 SPEC, production [206]). A `---x` without
            // separation is content even at column 0.
            if (line.starts_with('\t') && !trimmed.is_empty())
                && trimmed != "]"
                && trimmed != "}"
                || starts_with_document_marker_token(line)
            {
                return Err(Error::new(
                    ErrorKind::InvalidStartOfToken,
                    format!(
                        "A flow collection line may not start with a tab or a \
                         document marker: {line}"
                    ),
                    self.scanner.next_pos,
                    self.scanner.next_pos,
                ));
            }
        }
        Ok(())
    }

    /// In a block collection, a flow collection entry that starts on a
    /// new line must be more indented than the enclosing block
    /// collection (YAML 1.2.2 SPEC, 7.4.1 Flow Sequences / 7.4.2 Flow
    /// Mappings).
    pub(crate) fn check_flow_entry_indentation(
        &self,
        flow_start_line: usize,
    ) -> Result<(), Error> {
        if let Some(floor) = self.block_indent {
            let pos = self.scanner.next_pos;
            log::trace!(
                "check_flow_entry_indentation: floor={floor} line={} start={} \
                 col={}",
                pos.line,
                flow_start_line,
                pos.column
            );
            if pos.line > flow_start_line && pos.column <= floor + 1 {
                return Err(Error::new(
                    ErrorKind::LessIndentedWithoutParent,
                    format!(
                        "Flow collection entry is not indented enough                          (column {} must be > {floor})",
                        pos.column
                    ),
                    pos,
                    pos,
                ));
            }
        }
        Ok(())
    }

    /// Consume comment and empty lines so that `peek_line()` returns
    /// the next content line. Comments never affect indentation.
    pub(crate) fn skip_comment_and_empty_lines(&mut self) {
        while let Some(line) = self.scanner.peek_line() {
            let trimmed = line.trim_start_matches([' ', '\t']);
            if trimmed.is_empty() || trimmed.starts_with('#') {
                self.scanner.advance_till_linebreak();
            } else {
                break;
            }
        }
    }

    /// Skip separation (spaces and tabs) after a block indicator
    /// (`-`, `?`, `:`). When the separation contains a tab, the
    /// following content must be a flow node: a block collection
    /// indicator (`- `, `? `, `: `) or a key-looking token (ending
    /// with `:`) is rejected (yaml-test-suite:
    /// tabs-in-various-contexts).
    pub(crate) fn skip_block_indicator_separation(
        &mut self,
        mut saw_tab: bool,
    ) -> Result<(), Error> {
        while let Some(c) = self.scanner.peek_char() {
            match c {
                ' ' => {
                    self.scanner.next_char();
                }
                '\t' => {
                    saw_tab = true;
                    self.scanner.next_char();
                }
                _ => break,
            }
        }
        if !saw_tab {
            return Ok(());
        }
        let rest = self.scanner.remains();
        if tab_content_is_block_node(rest) {
            return Err(Error::new(
                ErrorKind::InvalidStartOfToken,
                "Tab(\\t) cannot be used as indentation before block node \
                 content"
                    .to_string(),
                self.scanner.next_pos,
                self.scanner.next_pos,
            ));
        }
        Ok(())
    }

    fn invalid_directive(&self, line: &str) -> Error {
        Error::new(
            ErrorKind::InvalidDirective,
            format!("Invalid directive: {line}"),
            self.scanner.next_pos,
            self.scanner.next_pos,
        )
    }

    /// Increment the node-nesting counter and fail once `max_depth` is
    /// exceeded. Every recursive "parse one more node" entry point
    /// (`handle_node`, `handle_flow_node`) must call this before doing
    /// any work; the caller is responsible for decrementing
    /// `self.depth` again once that work is done, however it returns.
    fn enter_node(&mut self) -> Result<(), Error> {
        self.depth += 1;
        if self.depth > self.max_depth {
            return Err(Error::new(
                ErrorKind::RecursionLimitExceeded,
                format!(
                    "YAML node nesting exceeds the maximum supported depth of \
                     {}",
                    self.max_depth
                ),
                self.scanner.next_pos,
                self.scanner.next_pos,
            ));
        }
        Ok(())
    }

    /// Skip leading comments/empty lines and classify the next node
    /// without consuming its content.
    #[allow(dead_code)]
    pub(crate) fn classify_node_start(
        &mut self,
        first_indent_count: usize,
        rest_indent_count: usize,
    ) -> Result<NodeStart, Error> {
        let offset = self.scanner.offset();
        let state = *self.cur_state();
        if let Some(cache) = self.node_start_cache.get()
            && cache.offset == offset
            && cache.state == state
            && cache.first_indent_count == first_indent_count
            && cache.rest_indent_count == rest_indent_count
        {
            return Ok(cache.result);
        }
        let result = self.classify_node_start_uncached(
            first_indent_count,
            rest_indent_count,
        );
        if let Ok(result) = result {
            self.node_start_cache.set(Some(NodeStartCache {
                offset,
                state,
                first_indent_count,
                rest_indent_count,
                result,
            }));
        }
        result
    }

    fn peek_content_line(
        &mut self,
        first_indent_count: usize,
    ) -> Result<Option<(&'a str, usize)>, Error> {
        let (line, indent_count) = loop {
            let Some(line) = self.scanner.peek_line() else {
                return Ok(None);
            };
            let indent_count = line.bytes().take_while(|b| *b == b' ').count();
            let trimmed = line[indent_count..].trim_start_matches('\t');
            if (trimmed.is_empty() && indent_count <= first_indent_count)
                || trimmed.starts_with('#')
            {
                self.scanner.advance_till_linebreak();
            } else {
                break (line, indent_count);
            }
        };
        if indent_count < first_indent_count {
            if self.cur_state().is_container() {
                return Ok(None);
            }
            return Err(Error::new(
                ErrorKind::LessIndentedWithoutParent,
                format!("Less indented but without parent: {line:?}"),
                self.scanner.next_pos,
                self.scanner.next_pos,
            ));
        }
        Ok(Some((line, indent_count)))
    }

    /// Classify an implicit block-map key. Most keys are plain scalars,
    /// so avoid the full node-start classification for the common case.
    pub(crate) fn classify_key_start(
        &mut self,
        first_indent_count: usize,
        rest_indent_count: usize,
    ) -> Result<NodeStart, Error> {
        let Some((line, indent_count)) =
            self.peek_content_line(first_indent_count)?
        else {
            return Ok(NodeStart::Empty);
        };
        let trimmed = &line[indent_count..];
        if !trimmed.starts_with('\t') {
            let code = strip_inline_comment(trimmed);
            match code.as_bytes().first().copied() {
                Some(b) if b.is_ascii_alphanumeric() || b == b'_' => {
                    return Ok(NodeStart::PlainScalar);
                }
                Some(b'\'') | Some(b'"') => {
                    return Ok(NodeStart::QuotedScalar);
                }
                Some(b'*') => return Ok(NodeStart::Alias),
                Some(b'[') => return Ok(NodeStart::FlowSequence),
                Some(b'{') => return Ok(NodeStart::FlowMap),
                _ => {}
            }
        }
        let node_start = self.classify_node_start_uncached(
            first_indent_count,
            rest_indent_count,
        )?;
        Ok(match node_start {
            NodeStart::BlockMap {
                trigger: BlockMapTrigger::QuotedKey,
                ..
            } => NodeStart::QuotedScalar,
            NodeStart::BlockMap {
                trigger:
                    BlockMapTrigger::AliasKey
                    | BlockMapTrigger::Separator
                    | BlockMapTrigger::TrailingColon,
                ..
            } => {
                let starts_with_alias = self
                    .scanner
                    .peek_line()
                    .map(|line| line.trim_start_matches(' ').starts_with('*'))
                    .unwrap_or(false);
                if starts_with_alias {
                    NodeStart::Alias
                } else {
                    NodeStart::PlainScalar
                }
            }
            NodeStart::BlockMap {
                trigger: BlockMapTrigger::FlowKey,
                ..
            } => {
                let indent_count = self
                    .scanner
                    .peek_line()
                    .map(|line| line.chars().take_while(|c| *c == ' ').count())
                    .unwrap_or(0);
                let remaining = &self.scanner.remains()[indent_count..];
                if remaining.starts_with('[') {
                    NodeStart::FlowSequence
                } else {
                    NodeStart::FlowMap
                }
            }
            other => other,
        })
    }

    fn classify_node_start_uncached(
        &mut self,
        first_indent_count: usize,
        rest_indent_count: usize,
    ) -> Result<NodeStart, Error> {
        let Some((line, indent_count)) =
            self.peek_content_line(first_indent_count)?
        else {
            return Ok(NodeStart::Empty);
        };

        let trimmed = &line[indent_count..];
        let code = strip_inline_comment(trimmed);
        if trimmed.starts_with('\t') {
            let after_tabs = trimmed.trim_start_matches('\t');
            if tab_content_is_block_node(after_tabs) {
                return Err(Error::new(
                    ErrorKind::InvalidStartOfToken,
                    "Tab(\\t) cannot be used as start of any YAML node"
                        .to_string(),
                    self.scanner.next_pos,
                    self.scanner.next_pos,
                ));
            }
            let leading = line.len() - after_tabs.len();
            self.scanner.advance(leading);
            return Ok(NodeStart::TabsConsumed);
        }
        if self.scanner.next_pos.column == 1 && is_document_end_marker(line) {
            return Ok(NodeStart::Empty);
        }
        if code.starts_with("- ") || code.starts_with("-\t") || code == "-" {
            let at_line_start = self.scanner.done_pos.column == 0
                || self.scanner.done_pos.line != self.scanner.next_pos.line
                || matches!(
                    self.scanner.peek_char(),
                    None | Some('\n') | Some('\r')
                );
            let indent_count = if at_line_start {
                indent_count
            } else {
                rest_indent_count + indent_count - first_indent_count
            };
            return Ok(NodeStart::BlockSequence { indent_count });
        }

        if !self.cur_state().is_block_map_value()
            && (code.starts_with('\'') || code.starts_with('"'))
            && quoted_scalar_is_key(code)
        {
            return Ok(NodeStart::BlockMap {
                first_indent_count: max(first_indent_count, indent_count),
                rest_indent_count: max(rest_indent_count, indent_count),
                trigger: BlockMapTrigger::QuotedKey,
            });
        }
        if code.starts_with('\'') || code.starts_with('"') {
            if quoted_scalar_is_key(code)
                && self.scanner.done_pos.line != self.scanner.next_pos.line
            {
                return Ok(NodeStart::BlockMap {
                    first_indent_count: max(first_indent_count, indent_count),
                    rest_indent_count: max(rest_indent_count, indent_count),
                    trigger: BlockMapTrigger::QuotedKey,
                });
            }
            return Ok(NodeStart::QuotedScalar);
        }

        if let Some(after_star) = code.strip_prefix('*') {
            let name_len = after_star
                .find(|c: char| {
                    c.is_whitespace()
                        || matches!(c, ',' | '[' | ']' | '{' | '}')
                })
                .unwrap_or(after_star.len());
            let after_name = after_star[name_len..].trim_start_matches(' ');
            if after_name.starts_with(':')
                && (after_name == ":"
                    || after_name.starts_with(": ")
                    || after_name.starts_with(":\t")
                    || after_name.starts_with(":#"))
            {
                return Ok(NodeStart::BlockMap {
                    first_indent_count: max(first_indent_count, indent_count),
                    rest_indent_count: max(rest_indent_count, indent_count),
                    trigger: BlockMapTrigger::AliasKey,
                });
            }
            return Ok(NodeStart::Alias);
        }

        if code.starts_with('[') || code.starts_with('{') {
            if flow_collection_is_key(code) {
                return Ok(NodeStart::BlockMap {
                    first_indent_count: max(first_indent_count, indent_count),
                    rest_indent_count: max(rest_indent_count, indent_count),
                    trigger: BlockMapTrigger::FlowKey,
                });
            }
            return Ok(if code.starts_with('[') {
                NodeStart::FlowSequence
            } else {
                NodeStart::FlowMap
            });
        }

        let key_column =
            if self.scanner.done_pos.line == self.scanner.next_pos.line {
                self.scanner.next_pos.column.saturating_sub(1)
            } else {
                indent_count
            };
        if find_key_value_separator(code).is_some() {
            return Ok(NodeStart::BlockMap {
                first_indent_count: max(first_indent_count, indent_count),
                rest_indent_count: max(rest_indent_count, key_column),
                trigger: BlockMapTrigger::Separator,
            });
        }
        if code == "?" || code.starts_with("? ") || code.starts_with("?\t") {
            return Ok(NodeStart::BlockMap {
                first_indent_count: max(first_indent_count, indent_count),
                rest_indent_count: max(rest_indent_count, indent_count),
                trigger: BlockMapTrigger::ExplicitKey,
            });
        }
        if code.ends_with(':') {
            return Ok(NodeStart::BlockMap {
                first_indent_count: max(first_indent_count, indent_count),
                rest_indent_count: max(rest_indent_count, key_column),
                trigger: BlockMapTrigger::TrailingColon,
            });
        }
        if code.starts_with('!') || code.starts_with('&') {
            return Ok(NodeStart::Properties);
        }
        if code.starts_with('%') {
            return Err(Error::new(
                ErrorKind::MissingDocumentEndMarkerBeforeDirective,
                format!(
                    "Directive is only allowed before document start marker \
                     `---` or after document end marker `...`, but got: {line}"
                ),
                self.scanner.next_pos,
                self.scanner.next_pos,
            ));
        }
        Ok(NodeStart::PlainScalar)
    }

    /// Parse exactly one scalar node and return its event without
    /// retaining the document event buffer.
    #[allow(dead_code)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn parse_scalar_event(
        &mut self,
        first_indent_count: usize,
        rest_indent_count: usize,
        anchor: Option<String>,
        tag: Option<String>,
        explicit_key: bool,
        scalar_start: Option<YamlPosition>,
        explicit_end: Option<YamlPosition>,
    ) -> Result<Option<YamlEvent>, Error> {
        self.begin_event_capture();
        let saved = self.in_explicit_key;
        self.in_explicit_key = explicit_key;
        let result = self.handle_scalar(
            first_indent_count,
            rest_indent_count,
            anchor,
            tag,
        );
        self.in_explicit_key = saved;
        let events = self.end_event_capture();
        result?;
        match events.len() {
            0 => Ok(None),
            1 => {
                let mut event =
                    events.into_iter().next().expect("length checked");
                if let Some(start) = scalar_start
                    && let YamlEvent::Scalar(_, _, _, _, event_start, _) =
                        &mut event
                {
                    *event_start = start;
                }
                if explicit_key
                    && matches!(
                        self.scanner.peek_char(),
                        Some('\n') | Some('\r')
                    )
                {
                    self.scanner.next_char();
                    if self.scanner.peek_char() == Some('\n') {
                        self.scanner.next_char();
                    }
                    if let YamlEvent::Scalar(_, _, _, _, _, end) = &mut event {
                        *end = self.scanner.done_pos;
                    }
                } else if explicit_key
                    && let YamlEvent::Scalar(
                        _,
                        _,
                        _,
                        YamlScalarStyle::Plain,
                        start,
                        end,
                    ) = &mut event
                    && start.line == end.line
                    && end.line < self.scanner.next_pos.line
                {
                    if let Some(hint) = explicit_end
                        && hint.line == end.line
                    {
                        *end = hint;
                    } else {
                        end.column += 1;
                    }
                }
                Ok(Some(event))
            }
            _ => Err(Error::new(
                ErrorKind::Bug,
                format!(
                    "scalar parser emitted {} events instead of one",
                    events.len()
                ),
                self.scanner.next_pos,
                self.scanner.next_pos,
            )),
        }
    }

    /// Parse flow-context node properties without parsing the decorated
    /// node.
    pub(crate) fn parse_flow_node_properties(
        &mut self,
        mut anchor: Option<String>,
        mut tag: Option<String>,
    ) -> Result<(Option<String>, Option<String>), Error> {
        self.scanner.skip_flow_separation();
        loop {
            match self.scanner.peek_char() {
                Some('&') => {
                    if anchor.is_some() {
                        return Err(Error::new(
                            ErrorKind::InvalidAnchor,
                            "Node can have at most one anchor".to_string(),
                            self.scanner.next_pos,
                            self.scanner.next_pos,
                        ));
                    }
                    anchor = Some(self.handle_anchor()?);
                    self.scanner.skip_flow_separation();
                }
                Some('!') => {
                    if tag.is_some() {
                        return Err(Error::new(
                            ErrorKind::InvalidAnchor,
                            "Node can have at most one tag".to_string(),
                            self.scanner.next_pos,
                            self.scanner.next_pos,
                        ));
                    }
                    tag = self.handle_tag()?;
                    self.scanner.skip_flow_separation();
                }
                _ => return Ok((anchor, tag)),
            }
        }
    }

    /// Parse one flow scalar and return its event directly.
    pub(crate) fn parse_flow_scalar_event(
        &mut self,
        anchor: Option<String>,
        tag: Option<String>,
    ) -> Result<YamlEvent, Error> {
        self.begin_event_capture();
        let result = match self.scanner.peek_char() {
            Some('\'') => self.handle_single_quoted_flow_scalar(anchor, tag, 0),
            Some('"') => self.handle_double_quoted_flow_scalar(anchor, tag, 0),
            Some(_) => self.handle_flow_plain_scalar(anchor, tag),
            None => Ok(()),
        };
        let events = self.end_event_capture();
        result?;
        match events.as_slice() {
            [event] => Ok(event.clone()),
            _ => Err(Error::new(
                ErrorKind::Bug,
                format!(
                    "flow scalar parser emitted {} events instead of one",
                    events.len()
                ),
                self.scanner.next_pos,
                self.scanner.next_pos,
            )),
        }
    }

    /// Consume block-context node properties and return the location of
    /// the node content they decorate. The scanner must be positioned at
    /// the first `&` or `!` property token.
    pub(crate) fn parse_block_node_prefix(
        &mut self,
        mut anchor: Option<String>,
        mut tag: Option<String>,
    ) -> Result<BlockNodePrefix, Error> {
        let first_indent_count;
        let rest_indent_count;
        let mut property_found = false;
        let first_property_is_anchor = self
            .scanner
            .peek_line()
            .map(|line| line.trim_start_matches(' ').starts_with('&'))
            .unwrap_or(false);
        let mut after_first_anchor = None;
        while let Some(property_line) = self.scanner.peek_line() {
            let property_trimmed = property_line.trim_start_matches(' ');
            let property_indent =
                property_line.chars().take_while(|c| *c == ' ').count();
            if self.cur_state().is_block_map_value()
                && self.scanner.done_pos.line != self.scanner.next_pos.line
                && let Some(floor) = self.block_indent
                && property_indent <= floor
            {
                break;
            }

            let first_token =
                property_trimmed.split([' ', '\t']).next().unwrap_or("");
            let is_prop_first =
                first_token.starts_with('!') || first_token.starts_with('&');
            let rest_after_first = property_trimmed[first_token.len()..]
                .trim_start_matches([' ', '\t']);
            let second_token =
                rest_after_first.split([' ', '\t']).next().unwrap_or("");
            let is_prop_second =
                second_token.starts_with('!') || second_token.starts_with('&');
            // Properties on a following line may belong to an implicit
            // mapping key of this node rather than to the node itself
            // (e.g. `&node\n&key key: value`). On the same line as the
            // property just consumed they are duplicate properties of
            // the same node, so let the checks below reject them instead
            // of breaking without consuming any input.
            if (anchor.is_some() || tag.is_some())
                && is_prop_first
                && is_prop_second
                && (property_trimmed.contains(": ")
                    || property_trimmed.ends_with(':'))
                && self.scanner.done_pos.line != self.scanner.next_pos.line
            {
                property_found = true;
                break;
            }

            if property_trimmed.starts_with('&') {
                if anchor.is_none() {
                    self.scanner.advance(property_indent);
                    anchor = Some(self.handle_anchor()?);
                    if after_first_anchor.is_none() {
                        after_first_anchor = Some(self.scanner.next_pos);
                    }
                    property_found = true;
                } else if let Some(after_anchor) =
                    property_trimmed.split_once([' ', '\t'])
                {
                    // A second anchor is allowed when it belongs to an
                    // implicit mapping key on a following line of the
                    // anchored node, e.g.
                    //      &node
                    //      &key key: value
                    let after_anchor = after_anchor.1.trim_start_matches(' ');
                    if (after_anchor.contains(": ")
                        || after_anchor.ends_with(':'))
                        && self.scanner.done_pos.line
                            != self.scanner.next_pos.line
                    {
                        property_found = true;
                        break;
                    }
                    return Err(Error::new(
                        ErrorKind::InvalidAnchor,
                        format!(
                            "Node can have at most one anchor, but got: \
                             {property_line}"
                        ),
                        self.scanner.next_pos,
                        self.scanner.next_pos,
                    ));
                } else {
                    return Err(Error::new(
                        ErrorKind::InvalidAnchor,
                        format!(
                            "Node can have at most one anchor, but got: \
                             {property_line}"
                        ),
                        self.scanner.next_pos,
                        self.scanner.next_pos,
                    ));
                }
            } else if property_trimmed.starts_with('!') {
                if tag.is_none() {
                    self.scanner.advance(property_indent);
                    tag = self.handle_tag()?;
                    property_found = true;
                } else {
                    return Err(Error::new(
                        ErrorKind::InvalidAnchor,
                        format!(
                            "Node can have at most one tag, but got: \
                             {property_line}"
                        ),
                        self.scanner.next_pos,
                        self.scanner.next_pos,
                    ));
                }
            } else {
                break;
            }
        }

        if !property_found {
            return Err(Error::new(
                ErrorKind::InvalidAnchor,
                "Node can have at most one anchor and one tag".to_string(),
                self.scanner.next_pos,
                self.scanner.next_pos,
            ));
        }

        if self.scanner.done_pos.line == self.scanner.next_pos.line
            && let Some(content_line) = self.scanner.peek_line()
        {
            let content_trimmed = content_line.trim_start_matches(' ');
            if content_trimmed.starts_with("- ") || content_trimmed == "-" {
                return Err(Error::new(
                    ErrorKind::InvalidAnchor,
                    format!(
                        "Node property cannot be placed before a block \
                         sequence entry on the same line: {content_line}"
                    ),
                    self.scanner.next_pos,
                    self.scanner.next_pos,
                ));
            }
        }

        self.skip_comment_and_empty_lines();
        let content_more_indented = self
            .block_indent
            .map(|indent| {
                self.scanner
                    .peek_line()
                    .map(|line| {
                        let line_indent =
                            line.chars().take_while(|c| *c == ' ').count();
                        line_indent > indent
                            || (self.cur_state().is_block_map_value()
                                && line_indent == indent
                                && line
                                    .trim_start_matches(' ')
                                    .starts_with("- "))
                    })
                    .unwrap_or(true)
            })
            .unwrap_or(true);

        if content_more_indented
            && self.scanner.done_pos.line != self.scanner.next_pos.line
            && let Some(content_line) = self.scanner.peek_line()
        {
            let content_indent =
                content_line.chars().take_while(|c| *c == ' ').count();
            first_indent_count = content_indent;
            rest_indent_count = content_indent;
        } else if self.scanner.done_pos.line == self.scanner.next_pos.line
            && !matches!(
                self.scanner.peek_char(),
                None | Some('\n') | Some('\r')
            )
        {
            first_indent_count = 0;
            rest_indent_count = self.scanner.done_pos.column;
        } else {
            return Ok(BlockNodePrefix::Empty {
                anchor,
                tag,
                pos: self.scanner.done_pos,
            });
        }

        Ok(BlockNodePrefix::Content {
            first_indent_count,
            rest_indent_count,
            anchor,
            tag,
            same_line: self.scanner.done_pos.line == self.scanner.next_pos.line,
            property_start: if first_property_is_anchor {
                after_first_anchor.unwrap_or(self.scanner.next_pos)
            } else {
                self.scanner.next_pos
            },
            anchor_was_first: first_property_is_anchor,
        })
    }

    /// Handle a container or scalar
    pub(crate) fn handle_node(
        &mut self,
        first_indent_count: usize,
        rest_indent_count: usize,
        anchor: Option<String>,
        tag: Option<String>,
    ) -> Result<(), Error> {
        let result = match self.enter_node() {
            Ok(()) => self.handle_node_impl(
                first_indent_count,
                rest_indent_count,
                anchor,
                tag,
            ),
            Err(e) => Err(e),
        };
        self.depth -= 1;
        result
    }

    fn handle_node_impl(
        &mut self,
        first_indent_count: usize,
        rest_indent_count: usize,
        mut anchor: Option<String>,
        mut tag: Option<String>,
    ) -> Result<(), Error> {
        log::trace!(
            "handle_node {} {} {:?} {:?}, {:?}",
            first_indent_count,
            rest_indent_count,
            anchor,
            tag,
            self.scanner.remains()
        );
        // Ignore less indented empty line and comment line
        while let Some(line) = self.scanner.peek_line() {
            let trimmed = line.trim_start_matches([' ', '\t']);
            let indent_count = line.chars().take_while(|c| *c == ' ').count();
            if (trimmed.is_empty() && indent_count <= first_indent_count)
                || trimmed.starts_with('#')
            {
                self.scanner.advance_till_linebreak();
                continue;
            } else {
                break;
            }
        }

        if let Some(line) = self.scanner.peek_line() {
            let indent_count = line.chars().take_while(|c| *c == ' ').count();

            if indent_count < first_indent_count {
                if self.cur_state().is_container() {
                    return Ok(());
                } else {
                    return Err(Error::new(
                        ErrorKind::LessIndentedWithoutParent,
                        format!("Less indented but without parent: {:?}", line),
                        self.scanner.next_pos,
                        {
                            self.scanner.next_line();
                            self.scanner.done_pos
                        },
                    ));
                }
            }

            let trimmed = line.trim_start_matches(' ');
            // Structural indicators after an inline comment are part
            // of the comment, not of the line's YAML structure (e.g.
            // `a # b: c` is the scalar `a` followed by a comment).
            let code = strip_inline_comment(trimmed);

            if code.starts_with("- ") || code.starts_with("-\t") || code == "-"
            {
                if self.cur_state().is_block_map_value()
                    && self.scanner.done_pos.line == self.scanner.next_pos.line
                {
                    // YAML 1.2.2 SPEC, 8.2.1. Block Sequences:
                    //     A block sequence entry is not allowed on the
                    //     same line as a mapping key.
                    return Err(Error::new(
                        ErrorKind::InvalidSequnceStartIndicator,
                        format!(
                            "Block sequence entry is not allowed on the \
                                 same                              line as a \
                                 mapping key: {line}"
                        ),
                        self.scanner.next_pos,
                        self.scanner.next_pos,
                    ));
                }
                // When the entry starts at the beginning of a line, the
                // sequence keeps that exact indentation (e.g. a mapping
                // value after an inline comment `hr: # c\n  - a`). When
                // the dash follows a parent entry on the same line (e.g.
                // `- - a`), the indentation is derived from the parent.
                let at_line_start = self.scanner.done_pos.column == 0
                    || self.scanner.done_pos.line != self.scanner.next_pos.line
                    || matches!(
                        self.scanner.peek_char(),
                        None | Some('\n') | Some('\r')
                    );
                let expected_indent_count = if at_line_start {
                    indent_count
                } else {
                    rest_indent_count + indent_count - first_indent_count
                };
                self.handle_block_seq(expected_indent_count, anchor, tag)?;
            } else if !self.cur_state().is_block_map_value()
                && (code.starts_with('\'') || code.starts_with('"'))
                && quoted_scalar_is_key(code)
            {
                // A quoted scalar followed by `:` is a mapping key,
                // e.g. `"foo\nbar": 23`.
                self.handle_block_map(
                    max(first_indent_count, indent_count),
                    max(rest_indent_count, indent_count),
                    anchor,
                    tag,
                )?;
            } else if code.starts_with('\'') || code.starts_with('"') {
                if quoted_scalar_is_key(code)
                    && self.scanner.done_pos.line != self.scanner.next_pos.line
                {
                    // A quoted scalar used as a block mapping key on a
                    // new line, e.g. `"key1" : scalar1` as the value of
                    // `"top1" :`; a quoted scalar followed by `:` on
                    // the same line as its own key (`a: 'b': c`) is an
                    // error.
                    self.handle_block_map(
                        max(first_indent_count, indent_count),
                        max(rest_indent_count, indent_count),
                        anchor,
                        tag,
                    )?;
                } else {
                    // Flow style does not care indentation
                    self.handle_scalar(
                        first_indent_count,
                        rest_indent_count,
                        anchor,
                        tag,
                    )?;
                    // In block context a quoted scalar may only be
                    // followed by a line break, comment or EOF
                    // (rejects e.g. `a: 'b': c`).
                    self.expect_flow_end_separation()?;
                }
            } else if let Some(after_star) = code.strip_prefix('*') {
                // An alias followed by `:` is a mapping key, e.g.
                // `*alias1 : scalar3`.
                let name_len = after_star
                    .find(|c: char| {
                        c.is_whitespace()
                            || matches!(c, ',' | '[' | ']' | '{' | '}')
                    })
                    .unwrap_or(after_star.len());
                let after_name = after_star[name_len..].trim_start_matches(' ');
                if after_name.starts_with(':')
                    && (after_name == ":"
                        || after_name.starts_with(": ")
                        || after_name.starts_with(":\t")
                        || after_name.starts_with(":#"))
                {
                    self.handle_block_map(
                        max(first_indent_count, indent_count),
                        max(rest_indent_count, indent_count),
                        anchor,
                        tag,
                    )?;
                } else {
                    // A standalone alias node cannot carry node
                    // properties (YAML 1.2.2 SPEC, 6.9.2: "an alias
                    // cannot be anchored"; the same applies to a tag,
                    // since an alias denotes a reference, not a new
                    // node). The flow path already rejects this; the
                    // block path used to silently drop the properties.
                    // Properties in front of an alias *key* are valid,
                    // because they decorate the enclosing mapping.
                    if anchor.is_some() || tag.is_some() {
                        return Err(Error::new(
                            ErrorKind::InvalidAnchor,
                            "Alias cannot carry node properties".to_string(),
                            self.scanner.next_pos,
                            self.scanner.next_pos,
                        ));
                    }
                    self.scanner.advance(indent_count);
                    let name = self.handle_alias()?;
                    self.push_event(YamlEvent::Alias(
                        name,
                        self.scanner.next_pos,
                    ));
                    // Consume a trailing comment on the alias's own line
                    // (e.g. `- *a # comment`) so the enclosing block
                    // collection sees the next line.
                    self.skip_comment_and_empty_lines();
                }
            } else if code.starts_with('[') || code.starts_with('{') {
                if flow_collection_is_key(code) {
                    // A flow collection used as a block mapping key,
                    // e.g. `[flow]: block` or `{a: b}: value`.
                    self.handle_block_map(
                        max(first_indent_count, indent_count),
                        max(rest_indent_count, indent_count),
                        anchor,
                        tag,
                    )?;
                } else {
                    // Flow style does not care about indentation, but
                    // the scanner may still sit at the line's leading
                    // spaces (e.g. `  [1, 2]`).
                    self.scanner.advance(indent_count);
                    if code.starts_with('[') {
                        self.handle_flow_seq(anchor, tag)?;
                    } else {
                        self.handle_flow_map(anchor, tag)?;
                    }
                    self.expect_flow_end_separation()?;
                }
            } else if find_key_value_separator(code).is_some() {
                if self.cur_state().is_block_map_value()
                    && self.scanner.done_pos.line == self.scanner.next_pos.line
                    && !self.in_explicit_value
                {
                    // A block mapping may not be a value on the same
                    // line as its own key (YAML 1.2.2 SPEC, 8.2.2),
                    // e.g. `a: b: c: d` is an error.
                    return Err(Error::new(
                        ErrorKind::InvalidImplicitKey,
                        format!(
                            "A block mapping cannot be the value of a mapping \
                             entry on the same line: {line}"
                        ),
                        self.scanner.next_pos,
                        self.scanner.next_pos,
                    ));
                }
                // Guess out the indent: the mapping's entries sit at
                // the key's own column. For a key that follows content
                // on the same line (e.g. a block sequence entry
                // `- key: value`, where the key sits at column 3) that
                // is the scanner's column; for a key at the start of a
                // new line it is the line's indentation.
                let key_column = if self.scanner.done_pos.line
                    == self.scanner.next_pos.line
                {
                    self.scanner.next_pos.column.saturating_sub(1)
                } else {
                    indent_count
                };
                self.handle_block_map(
                    max(first_indent_count, indent_count),
                    max(rest_indent_count, key_column),
                    anchor,
                    tag,
                )?;
            } else if code == "?"
                || code.starts_with("? ")
                || code.starts_with("?\t")
            {
                // Explicit mapping keys, e.g. `? key`.
                self.handle_block_map(
                    max(first_indent_count, indent_count),
                    max(rest_indent_count, indent_count),
                    anchor,
                    tag,
                )?;
            } else if code.ends_with(':') {
                // A block mapping key ending with `:`. Guess out the
                // indent: the mapping's entries sit at the key's own
                // column. For a key that follows content on the same
                // line (e.g. a block sequence entry `- key:` where the
                // key sits at column 3) that is the scanner's column,
                // for a key at the start of a new line it is the
                // line's indentation.
                let key_column = if self.scanner.done_pos.line
                    == self.scanner.next_pos.line
                {
                    self.scanner.next_pos.column.saturating_sub(1)
                } else {
                    indent_count
                };
                self.handle_block_map(
                    max(first_indent_count, indent_count),
                    max(rest_indent_count, key_column),
                    anchor,
                    tag,
                )?;
            } else if code.starts_with('!') || code.starts_with('&') {
                self.scanner.advance(indent_count);
                // YAML 1.2.2 SPEC, 6.9. Node Properties:
                //      Node properties may appear in any order, but each
                //      at most once.

                //      Node properties may appear in any order, but each
                //      at most once.
                let mut property_found = false;
                while let Some(property_line) = self.scanner.peek_line() {
                    let property_trimmed =
                        property_line.trim_start_matches(' ');
                    let property_indent =
                        property_line.chars().take_while(|c| *c == ' ').count();
                    // Node properties of a mapping value on a new line
                    // must be indented deeper than the mapping; a line
                    // at the same indentation belongs to the parent
                    // (e.g. `key: &x\n!!map` — the `!!map` is a new
                    // key).
                    if self.cur_state().is_block_map_value()
                        && self.scanner.done_pos.line
                            != self.scanner.next_pos.line
                        && let Some(floor) = self.block_indent
                        && property_indent <= floor
                    {
                        break;
                    }
                    // A line whose first two tokens are node properties
                    // and which contains `: ` is an implicit mapping key
                    // of this node, not another property (e.g.
                    // `&a !!str key: v`, `!!str &a key: v`).
                    let first_token = property_trimmed
                        .split([' ', '\t'])
                        .next()
                        .unwrap_or("");
                    let is_prop_first = first_token.starts_with('!')
                        || first_token.starts_with('&');
                    let rest_after_first = property_trimmed
                        [first_token.len()..]
                        .trim_start_matches([' ', '\t']);
                    let second_token = rest_after_first
                        .split([' ', '\t'])
                        .next()
                        .unwrap_or("");
                    let is_prop_second = second_token.starts_with('!')
                        || second_token.starts_with('&');
                    if is_prop_first
                        && is_prop_second
                        && (property_trimmed.contains(": ")
                            || property_trimmed.ends_with(':'))
                        && self.scanner.done_pos.line
                            != self.scanner.next_pos.line
                    {
                        property_found = true;
                        break;
                    }
                    if property_trimmed.starts_with('&') {
                        if anchor.is_none() {
                            self.scanner.advance(property_indent);
                            anchor = Some(self.handle_anchor()?);
                            property_found = true;
                        } else if let Some(after_anchor) =
                            property_trimmed.split_once([' ', '\t'])
                        {
                            // A second anchor is allowed when it belongs
                            // to an implicit mapping key on a following
                            // line of the anchored node, e.g.
                            //      &node
                            //      &key key: value
                            let after_anchor =
                                after_anchor.1.trim_start_matches(' ');
                            if (after_anchor.contains(": ")
                                || after_anchor.ends_with(':'))
                                && self.scanner.done_pos.line
                                    != self.scanner.next_pos.line
                            {
                                property_found = true;
                                break;
                            } else {
                                return Err(Error::new(
                                    ErrorKind::InvalidAnchor,
                                    format!(
                                        "Node can have at most one anchor, \
                                         but got: {property_line}"
                                    ),
                                    self.scanner.next_pos,
                                    self.scanner.next_pos,
                                ));
                            }
                        } else {
                            return Err(Error::new(
                                ErrorKind::InvalidAnchor,
                                format!(
                                    "Node can have at most one anchor, but \
                                     got: {property_line}"
                                ),
                                self.scanner.next_pos,
                                self.scanner.next_pos,
                            ));
                        }
                    } else if property_trimmed.starts_with('!') {
                        if tag.is_none() {
                            self.scanner.advance(property_indent);
                            // Tag decorating its container
                            tag = self.handle_tag()?;
                            property_found = true;
                        } else {
                            return Err(Error::new(
                                ErrorKind::InvalidAnchor,
                                format!(
                                    "Node can have at most one tag, but got: \
                                     {property_line}"
                                ),
                                self.scanner.next_pos,
                                self.scanner.next_pos,
                            ));
                        }
                    } else {
                        break;
                    }
                }
                if !property_found {
                    return Err(Error::new(
                        ErrorKind::InvalidAnchor,
                        format!(
                            "Node can have at most one anchor and one tag, \
                             but got: {line}"
                        ),
                        self.scanner.next_pos,
                        self.scanner.next_pos,
                    ));
                }
                if self.scanner.done_pos.line == self.scanner.next_pos.line
                    && let Some(content_line) = self.scanner.peek_line()
                {
                    let content_trimmed = content_line.trim_start_matches(' ');
                    if content_trimmed.starts_with("- ")
                        || content_trimmed == "-"
                    {
                        return Err(Error::new(
                            ErrorKind::InvalidAnchor,
                            format!(
                                "Node property cannot be placed before a \
                                 block sequence entry on the same line: \
                                 {content_line}"
                            ),
                            self.scanner.next_pos,
                            self.scanner.next_pos,
                        ));
                    }
                }
                // The node properties may be followed by the content on
                // the same line or on a following line. When the
                // properties ended at a line break, the content may sit
                // at a different indentation than the properties (e.g.
                // `!foo\n>1`), so re-derive the indentation from the
                // content line. The content line must be more indented
                // than the enclosing block collection, otherwise the
                // properties decorate an empty node and the next line
                // belongs to the parent (e.g. `- &a\n- b`).
                self.skip_comment_and_empty_lines();
                let content_more_indented = self
                    .block_indent
                    .map(|indent| {
                        self.scanner
                            .peek_line()
                            .map(|l| {
                                let l_indent =
                                    l.chars().take_while(|c| *c == ' ').count();
                                l_indent > indent
                                    // A zero-indented block sequence is a
                                    // valid mapping value (e.g.
                                    // `seq:\n &a\n- 1`), so the properties
                                    // decorate the sequence.
                                    || (self.cur_state().is_block_map_value()
                                        && l_indent == indent
                                        && l.trim_start_matches(' ')
                                            .starts_with("- "))
                            })
                            .unwrap_or(true)
                    })
                    .unwrap_or(true);
                if content_more_indented
                    && self.scanner.done_pos.line != self.scanner.next_pos.line
                    && let Some(content_line) = self.scanner.peek_line()
                {
                    let content_indent =
                        content_line.chars().take_while(|c| *c == ' ').count();
                    self.handle_node(
                        content_indent,
                        content_indent,
                        anchor,
                        tag,
                    )?;
                } else if self.scanner.done_pos.line
                    == self.scanner.next_pos.line
                    && !matches!(
                        self.scanner.peek_char(),
                        None | Some('\n') | Some('\r')
                    )
                {
                    // The content follows the node properties on the
                    // same line (e.g. `!<!bar> baz`); it is a same-line
                    // value starting at the current column.
                    self.handle_node(
                        0,
                        self.scanner.done_pos.column,
                        anchor,
                        tag,
                    )?;
                } else {
                    // The node properties decorate an empty node: the
                    // next line belongs to the parent context (e.g.
                    // `- &a\n- a`), so emit an empty scalar.
                    self.push_event(YamlEvent::Scalar(
                        anchor,
                        tag,
                        String::new(),
                        YamlScalarStyle::Plain,
                        self.scanner.done_pos,
                        self.scanner.done_pos,
                    ));
                }
            } else if self.scanner.next_pos.column == 1
                && is_document_end_marker(line)
            {
                // Document end marker with an empty document: emit an
                // empty scalar node (the stream handler emits the
                // `DocumentEnd`).
                self.push_event(YamlEvent::Scalar(
                    None,
                    None,
                    String::new(),
                    YamlScalarStyle::Plain,
                    self.scanner.done_pos,
                    self.scanner.done_pos,
                ));
                return Ok(());
            } else if code.starts_with('%') {
                return Err(Error::new(
                    ErrorKind::MissingDocumentEndMarkerBeforeDirective,
                    format!(
                        "Directive is only allowed before document start \
                         marker `---` or after document end marker `...`, but \
                         got: {line}"
                    ),
                    self.scanner.next_pos,
                    self.scanner.next_pos,
                ));
            } else if line.trim_start_matches(' ').starts_with('\t') {
                // A tab used as indentation is not allowed, except when
                // the node is a flow collection (self-delimiting) or a
                // plain scalar: only block-node-looking content (block
                // indicators or key-looking tokens) is rejected.
                let after_tabs = line.trim_start_matches([' ', '\t']);
                if tab_content_is_block_node(after_tabs) {
                    return Err(Error::new(
                        ErrorKind::InvalidStartOfToken,
                        "Tab(\\t) cannot be used as start of any YAML node"
                            .to_string(),
                        self.scanner.next_pos,
                        self.scanner.next_pos,
                    ));
                }
                let leading = line
                    .chars()
                    .take_while(|c| matches!(c, ' ' | '\t'))
                    .count();
                self.scanner.advance(leading);
                // Parse the content as a fresh node at the current
                // scanner position (the original indentation arguments
                // describe the line start, not the content after the
                // tabs).
                self.handle_node(0, 0, anchor, tag)?;
            } else {
                self.handle_scalar(
                    first_indent_count,
                    rest_indent_count,
                    anchor,
                    tag,
                )?;
            }
        } else {
            // No content: an empty scalar node (e.g. an empty document
            // or standalone node properties at EOF).
            self.push_event(YamlEvent::Scalar(
                anchor,
                tag,
                String::new(),
                YamlScalarStyle::Plain,
                self.scanner.done_pos,
                self.scanner.done_pos,
            ));
        }
        Ok(())
    }

    /// After a flow collection in block context, only spaces, a line
    /// break, a comment or EOF may follow.
    pub(crate) fn expect_flow_end_separation(&mut self) -> Result<(), Error> {
        let mut saw_space = false;
        while self.scanner.peek_char() == Some(' ') {
            saw_space = true;
            self.scanner.next_char();
        }
        match self.scanner.peek_char() {
            None | Some('\n') | Some('\r') => Ok(()),
            // The comment must be separated from the closing indicator
            // by a space (`]#comment` is an error).
            Some('#') if saw_space => Ok(()),
            // A flow collection may itself be an implicit block-mapping
            // key, in which case the following `:` belongs to the map.
            Some(':') if self.cur_state().is_block_map_key() => Ok(()),
            Some(c) => Err(Error::new(
                ErrorKind::UnexpectedYamlNodeType,
                format!(
                    "Expecting a line break or comment after a flow \
                     collection, but got '{c}'"
                ),
                self.scanner.next_pos,
                self.scanner.next_pos,
            )),
        }
    }

    /// Handle a node inside a flow collection. The entry terminators
    /// (`,` plus `]` or `}`) are handled by the caller.
    pub(crate) fn handle_flow_node(&mut self) -> Result<(), Error> {
        let result = match self.enter_node() {
            Ok(()) => self.handle_flow_node_impl(),
            Err(e) => Err(e),
        };
        self.depth -= 1;
        result
    }

    fn handle_flow_node_impl(&mut self) -> Result<(), Error> {
        self.scanner.skip_flow_separation();
        // YAML 1.2.2 SPEC, 6.9. Node Properties:
        //      Node properties may appear in any order, but each at
        //      most once.
        let mut anchor = None;
        let mut tag = None;
        loop {
            match self.scanner.peek_char() {
                Some('&') if anchor.is_none() => {
                    anchor = Some(self.handle_anchor()?);
                    self.scanner.skip_flow_separation();
                }
                Some('!') if tag.is_none() => {
                    tag = self.handle_tag()?;
                    self.scanner.skip_flow_separation();
                }
                _ => break,
            }
        }
        match self.scanner.peek_char() {
            Some('[') => self.handle_flow_seq(anchor, tag)?,
            Some('{') => self.handle_flow_map(anchor, tag)?,
            Some('*') => {
                if anchor.is_some() || tag.is_some() {
                    return Err(Error::new(
                        ErrorKind::InvalidAnchor,
                        "Alias cannot carry node properties".to_string(),
                        self.scanner.next_pos,
                        self.scanner.next_pos,
                    ));
                }
                let name = self.handle_alias()?;
                self.push_event(YamlEvent::Alias(name, self.scanner.next_pos));
            }
            Some('"') => {
                self.handle_double_quoted_flow_scalar(anchor, tag, 0)?
            }
            Some('\'') => {
                self.handle_single_quoted_flow_scalar(anchor, tag, 0)?
            }
            Some(',') | Some(']') | Some('}') | None => {
                // Empty node, e.g. an omitted value in a flow mapping.
                let pos = self.scanner.next_pos;
                self.push_event(YamlEvent::Scalar(
                    anchor,
                    tag,
                    String::new(),
                    YamlScalarStyle::Plain,
                    pos,
                    pos,
                ));
            }
            Some(_) => self.handle_flow_plain_scalar(anchor, tag)?,
        }
        Ok(())
    }
}

/// Whether a line starting with a quoted scalar is followed by `:`,
/// i.e. the quoted scalar is a mapping key (`"foo": 23`) rather than a
/// standalone scalar (`"foo"`).
pub(crate) fn quoted_scalar_is_key(trimmed: &str) -> bool {
    let Some(quote) = trimmed.chars().next() else {
        return false;
    };
    if quote != '\'' && quote != '"' {
        return false;
    }
    let mut escaped = false;
    for (i, c) in trimmed.char_indices().skip(1) {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' && quote == '"' {
            escaped = true;
            continue;
        }
        if c == quote {
            let rest = &trimmed[i + c.len_utf8()..];
            return rest.trim_start_matches(' ').starts_with(':');
        }
    }
    false
}

/// Whether a trimmed line is a flow collection used as a block
/// mapping key, e.g. `[flow]: block` or `{a: b}: value`: the line
/// starts with `[`/`{` and a `:` key separator follows the matching
/// closing indicator.
pub(crate) fn flow_collection_is_key(trimmed: &str) -> bool {
    let mut depth = 0usize;
    let mut in_squote = false;
    let mut in_dquote = false;
    let mut escaped = false;
    for (i, c) in trimmed.char_indices() {
        if in_dquote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_dquote = false;
            }
            continue;
        }
        if in_squote {
            if c == '\'' {
                in_squote = false;
            }
            continue;
        }
        match c {
            '"' => in_dquote = true,
            '\'' => in_squote = true,
            '[' | '{' => depth += 1,
            ']' | '}' => {
                if depth == 1 {
                    // Check for a `:` key separator right after the
                    // matching closing indicator.
                    let after: &str =
                        trimmed[i + c.len_utf8()..].trim_start_matches(' ');
                    return after == ":"
                        || after.starts_with(": ")
                        || after.starts_with(":\t")
                        || after.starts_with(":#");
                }
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    false
}

/// Find the `:` that separates an implicit mapping key from its value
/// (`: ` or `:\t`); `None` when the line has no key/value separator.
/// A trailing `:` (key with no value) is handled separately by the
/// callers.
pub(crate) fn find_key_value_separator(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut first_tab = None;
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b':' {
            match bytes[i + 1] {
                b' ' => return Some(i),
                b'\t' if first_tab.is_none() => first_tab = Some(i),
                _ => {}
            }
        }
        i += 1;
    }
    first_tab
}

/// Whether `line` starts (at column 0) with the `---` or `...` marker
/// token followed by separation or the end of the line. Such a line is
/// forbidden as content (YAML 1.2.2 SPEC, production [206]
/// `c-forbidden`), even when trailing content makes it an invalid
/// document marker line.
pub(crate) fn starts_with_document_marker_token(line: &str) -> bool {
    ["---", "..."]
        .iter()
        .any(|marker| match line.strip_prefix(marker) {
            Some(rest) => rest.is_empty() || rest.starts_with([' ', '\t']),
            None => false,
        })
}

/// Whether `line` is a document start marker `---`, optionally
/// followed by separation (space or tab), a comment or nothing
/// (YAML 1.2.2 SPEC, 6.3 / 9.1).
///
/// A document marker is only recognized at the start of a line
/// (column 0, YAML 1.2.2 SPEC, 9.1.2): an indented `---` is ordinary
/// content. Callers must therefore pass the line as it appears in the
/// input, without stripping its indentation.
pub(crate) fn is_document_start_marker(line: &str) -> bool {
    if line == "---" {
        return true;
    }
    if let Some(rest) = line.strip_prefix("---") {
        // A `---` followed directly by a non-space character (`---#x`
        // or `---x`) is ordinary plain-scalar content, not a document
        // marker (YAML 1.2.2 SPEC, production [206]: `c-forbidden`
        // requires a line break, white space or end of input after the
        // marker).
        return rest.starts_with([' ', '\t']);
    }
    false
}

/// Return `line` with a trailing inline comment removed. A comment
/// starts at a `#` preceded by a space or tab (YAML 1.2.2 SPEC, 7.1);
/// `#` characters inside single- or double-quoted scalars are content.
/// Used only for structural lookahead, never to change what the scalar
/// scanners see.
pub(crate) fn strip_inline_comment(line: &str) -> &str {
    if !line.contains('#') {
        return line.trim_end_matches([' ', '\t']);
    }
    let mut prev = '\0';
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (i, c) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_double = false;
            }
        } else if in_single {
            // A doubled `''` toggles twice, leaving the state inside
            // the quoted scalar, which is exactly right.
            if c == '\'' {
                in_single = false;
            }
        } else {
            match c {
                '\'' => in_single = true,
                '"' => in_double = true,
                '#' if i == 0 || matches!(prev, ' ' | '\t') => {
                    return line[..i].trim_end_matches([' ', '\t']);
                }
                _ => {}
            }
        }
        prev = c;
    }
    line.trim_end_matches([' ', '\t'])
}

/// Find the start of an inline comment: a `#` preceded by a space or
/// a tab (YAML 1.2.2 SPEC, 7.1).
pub(crate) fn find_comment_start(line: &str) -> Option<usize> {
    let mut prev = '\0';
    for (i, c) in line.char_indices() {
        if c == '#' && matches!(prev, ' ' | '\t') {
            return Some(i);
        }
        prev = c;
    }
    None
}

/// Whether content that follows a tab separation looks like a block
/// node and is therefore invalid: a block collection indicator
/// (`- `, `? `, `: `) or a key-looking token ending with `:`
/// (yaml-test-suite: tabs-in-various-contexts,
/// tabs-that-look-like-indentation).
pub(crate) fn tab_content_is_block_node(content: &str) -> bool {
    let mut chars = content.chars();
    let Some(c) = chars.next() else {
        return false;
    };
    let second = chars.next();
    if matches!(c, '-' | '?' | ':')
        && matches!(
            second,
            None | Some(' ') | Some('\t') | Some('\n') | Some('\r')
        )
    {
        return true;
    }
    let token: String = content
        .chars()
        .take_while(|c| !matches!(c, ' ' | '\t' | '\n' | '\r'))
        .collect();
    token.ends_with(':')
}

/// Whether `line` is a document end marker `...`, optionally followed
/// by a comment (YAML 1.2.2 SPEC, 9.3.2.3).
///
/// As with [`is_document_start_marker`], the marker is only recognized
/// at column 0; an indented `...` is ordinary content, so callers must
/// pass the raw line.
pub(crate) fn is_document_end_marker(line: &str) -> bool {
    if line == "..." {
        return true;
    }
    if let Some(rest) = line.strip_prefix("...") {
        // The marker must be followed by separation: either trailing
        // white space, or a comment introduced by white space
        // (YAML 1.2.2 SPEC, production [204]: `...` not followed by a
        // non-white character).
        if !rest.starts_with([' ', '\t']) {
            return false;
        }
        let after = rest.trim_start_matches([' ', '\t']);
        return after.is_empty() || after.starts_with('#');
    }
    false
}

/// Whether `s` looks like a YAML version `major.minor` with digit
/// components (any version is accepted, like libyaml).
fn is_valid_yaml_version(s: &str) -> bool {
    let Some((major, minor)) = s.split_once('.') else {
        return false;
    };
    !major.is_empty()
        && !minor.is_empty()
        && major.chars().all(|c| c.is_ascii_digit())
        && minor.chars().all(|c| c.is_ascii_digit())
}

/// Whether `s` is a valid tag handle: `!`, `!!`, or `!name!`.
fn is_valid_tag_handle(s: &str) -> bool {
    if s == "!" || s == "!!" {
        return true;
    }
    if let Some(name) = s.strip_prefix('!').and_then(|r| r.strip_suffix('!')) {
        // The handle name is `ns-word-char+` (ASCII letters, digits
        // and `-`); YAML 1.2.2 SPEC, production [97].
        return !name.is_empty()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    }
    false
}

#[cfg(test)]
mod test {
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::YamlPosition;

    #[test]
    fn test_document_explcitly_start() {
        assert_eq!(
            YamlParser::parse_to_events("\n\r\n---").unwrap(),
            vec![
                YamlEvent::StreamStart,
                YamlEvent::DocumentStart(true, YamlPosition::new(3, 1)),
                YamlEvent::Scalar(
                    None,
                    None,
                    String::new(),
                    YamlScalarStyle::Plain,
                    YamlPosition::new(3, 3),
                    YamlPosition::new(3, 3)
                ),
                YamlEvent::DocumentEnd(false, YamlPosition::new(3, 3)),
                YamlEvent::StreamEnd,
            ]
        )
    }

    #[test]
    fn test_document_explcitly_start_and_end() {
        assert_eq!(
            YamlParser::parse_to_events("\n\r\n---\na\n...").unwrap(),
            vec![
                YamlEvent::StreamStart,
                YamlEvent::DocumentStart(true, YamlPosition::new(3, 1)),
                YamlEvent::Scalar(
                    None,
                    None,
                    "a".to_string(),
                    YamlScalarStyle::Plain,
                    YamlPosition::new(4, 1),
                    YamlPosition::new(4, 1)
                ),
                YamlEvent::DocumentEnd(true, YamlPosition::new(5, 1)),
                YamlEvent::StreamEnd,
            ]
        )
    }

    #[test]
    fn test_document_with_comment() {
        assert_eq!(
            YamlParser::parse_to_events("\n\r\n--- # test command\n...")
                .unwrap(),
            vec![
                YamlEvent::StreamStart,
                YamlEvent::DocumentStart(true, YamlPosition::new(3, 1)),
                YamlEvent::Scalar(
                    None,
                    None,
                    String::new(),
                    YamlScalarStyle::Plain,
                    YamlPosition::new(3, 19),
                    YamlPosition::new(3, 19)
                ),
                YamlEvent::DocumentEnd(true, YamlPosition::new(4, 1)),
                YamlEvent::StreamEnd,
            ]
        )
    }

    #[test]
    fn test_alias_with_trailing_comment_in_sequence() {
        // A trailing comment on the alias's own line must not end the
        // enclosing block sequence (yaml-test-suite:
        // spec-example-2-10-node-for-sammy-sosa-appears-twice-in-this-document).
        let events =
            YamlParser::parse_to_events("- *a # comment\n- b\n").unwrap();
        let mut events_str = String::new();
        for event in events {
            events_str.push_str(&event.to_string());
            events_str.push('\n');
        }
        assert_eq!(
            "+STR\n+DOC\n+SEQ\n=ALI *a\n=VAL :b\n-SEQ\n-DOC\n-STR\n",
            events_str
        );
    }
}
