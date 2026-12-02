// SPDX-License-Identifier: Apache-2.0

use std::collections::VecDeque;

use crate::{
    Error, ErrorKind, YamlCollectionStyle, YamlEvent, YamlParser, YamlPosition,
    YamlScalarStyle, YamlState,
    parser::{
        BlockMapTrigger, BlockNodePrefix, NodeStart, is_document_end_marker,
        is_document_start_marker, quoted_scalar_is_key,
        tab_content_is_block_node,
    },
};

/// A pull parser that keeps only the active collections and the
/// current node's events in memory.
///
/// Every node kind is parsed through resumable collection and node
/// frames; the recursive parser is used only as a differential test
/// oracle.
#[derive(Debug)]
pub(crate) struct StreamingParser<'a> {
    input: &'a str,
    parser: YamlParser<'a>,
    frames: Vec<Frame>,
    pending: VecDeque<YamlEvent>,
    stream_started: bool,
    stream_finished: bool,
    in_document: bool,
    root_started: bool,
    validation_start_offset: usize,
    validation_start_line: usize,
    document_start_offset: usize,
    document_start_line: usize,
}

impl<'a> StreamingParser<'a> {
    pub(crate) fn new(input: &'a str, max_depth: usize) -> Result<Self, Error> {
        Self::new_at(input, max_depth, 1)
    }

    pub(crate) fn new_at(
        input: &'a str,
        max_depth: usize,
        start_line: usize,
    ) -> Result<Self, Error> {
        let input = YamlParser::strip_bom(input);
        let parser = YamlParser::new_streaming_at(input, max_depth, start_line);
        Ok(Self {
            input,
            parser,
            frames: Vec::new(),
            pending: VecDeque::new(),
            stream_started: false,
            stream_finished: false,
            in_document: false,
            root_started: false,
            validation_start_offset: 0,
            validation_start_line: start_line,
            document_start_offset: 0,
            document_start_line: start_line,
        })
    }

    pub(crate) fn input(&self) -> &'a str {
        self.input
    }

    pub(crate) fn next_event(&mut self) -> Result<Option<YamlEvent>, Error> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Ok(Some(event));
            }
            self.drain_parser_events();
            if let Some(event) = self.pending.pop_front() {
                return Ok(Some(event));
            }

            if !self.stream_started {
                self.stream_started = true;
                return Ok(Some(YamlEvent::StreamStart));
            }
            if self.stream_finished {
                return Ok(None);
            }

            if !self.in_document {
                self.document_start_offset = self.parser.offset();
                self.document_start_line = self.parser.current_line();
                if !self.parser.prepare_document()? {
                    crate::YamlParser::validate_input_from(
                        &self.input[self.validation_start_offset
                            ..self.parser.offset()],
                        self.validation_start_line,
                    )?;
                    self.stream_finished = true;
                    return Ok(Some(YamlEvent::StreamEnd));
                }
                self.in_document = true;
                self.root_started = false;
                self.drain_parser_events();
                continue;
            }

            if !self.root_started {
                self.root_started = true;
                if !self.start_node(
                    0,
                    0,
                    None,
                    None,
                    NodeMode::Normal,
                    None,
                    None,
                )? {
                    self.finish_current_document()?;
                }
                continue;
            }

            if self.frames.is_empty() {
                self.finish_current_document()?;
                continue;
            }

            let mut frame = self.frames.pop().expect("frame checked above");
            let action = frame.step(&mut self.parser)?;
            match action {
                FrameAction::Continue => self.frames.push(frame),
                FrameAction::NeedChild(args) => {
                    self.frames.push(frame);
                    self.start_node(
                        args.first_indent_count,
                        args.rest_indent_count,
                        args.anchor,
                        args.tag,
                        args.mode,
                        args.scalar_start,
                        args.scalar_end,
                    )?;
                }
                FrameAction::Done => {
                    let parent_expects_key_separator = matches!(
                        self.frames.last(),
                        Some(Frame::BlockMap(frame))
                            if matches!(
                                frame.stage,
                                BlockMapStage::AwaitImplicitKey { .. }
                                    | BlockMapStage::AwaitExplicitKey { .. }
                            )
                    );
                    if frame.is_flow()
                        && !self.frames.last().is_some_and(Frame::is_flow)
                        && !parent_expects_key_separator
                    {
                        self.parser.expect_flow_end_separation()?;
                    }
                }
            }
            self.drain_parser_events();
        }
    }

    fn finish_current_document(&mut self) -> Result<(), Error> {
        self.parser.reset_document_flags();
        self.parser.finish_document()?;
        crate::YamlParser::validate_input_from(
            &self.input[self.document_start_offset..self.parser.offset()],
            self.document_start_line,
        )?;
        self.validation_start_offset = self.parser.offset();
        self.validation_start_line = self.parser.current_line();
        self.drain_parser_events();
        self.in_document = false;
        self.root_started = false;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn start_node(
        &mut self,
        mut first_indent_count: usize,
        mut rest_indent_count: usize,
        mut anchor: Option<String>,
        mut tag: Option<String>,
        mode: NodeMode,
        scalar_start: Option<YamlPosition>,
        scalar_end: Option<YamlPosition>,
    ) -> Result<bool, Error> {
        if self.frames.len() >= self.parser.max_depth() {
            return Err(Error::new(
                ErrorKind::RecursionLimitExceeded,
                format!(
                    "YAML node nesting exceeds the maximum supported depth of \
                     {}",
                    self.parser.max_depth()
                ),
                self.parser.scanner.next_pos,
                self.parser.scanner.next_pos,
            ));
        }
        if mode == NodeMode::Flow {
            return self.start_flow_node(anchor, tag);
        }
        if mode == NodeMode::ExplicitKey
            && self
                .parser
                .scanner
                .peek_line()
                .map(|line| line.trim_start_matches(' ').starts_with(':'))
                .unwrap_or(false)
        {
            let pos = scalar_start.unwrap_or(self.parser.scanner.next_pos);
            self.parser.push_event(YamlEvent::Scalar(
                anchor,
                tag,
                String::new(),
                YamlScalarStyle::Plain,
                pos,
                pos,
            ));
            return Ok(false);
        }
        let node_start_pos = self.parser.scanner.next_pos;

        let starts_with_properties = self
            .parser
            .scanner
            .peek_line()
            .map(|line| {
                let trimmed = line.trim_start_matches(' ');
                trimmed.starts_with('&') || trimmed.starts_with('!')
            })
            .unwrap_or(false);
        let mut node_start = if starts_with_properties {
            NodeStart::Properties
        } else {
            self.parser
                .classify_node_start(first_indent_count, rest_indent_count)?
        };
        if mode == NodeMode::ImplicitKey {
            node_start = match node_start {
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
                        .parser
                        .scanner
                        .peek_line()
                        .map(|line| {
                            line.trim_start_matches(' ').starts_with('*')
                        })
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
                        .parser
                        .scanner
                        .peek_line()
                        .map(|line| {
                            line.chars().take_while(|c| *c == ' ').count()
                        })
                        .unwrap_or(0);
                    let remaining =
                        &self.parser.scanner.remains()[indent_count..];
                    if remaining.starts_with('[') {
                        NodeStart::FlowSequence
                    } else {
                        NodeStart::FlowMap
                    }
                }
                other => other,
            };
        }

        match node_start {
            NodeStart::BlockSequence { indent_count } => {
                self.frames.push(Frame::BlockSequence(
                    BlockSequenceFrame::new(indent_count, anchor, tag),
                ));
                Ok(true)
            }
            NodeStart::BlockMap {
                first_indent_count,
                rest_indent_count,
                trigger,
            } => {
                self.frames.push(Frame::BlockMap(BlockMapFrame::new(
                    first_indent_count,
                    rest_indent_count,
                    anchor,
                    tag,
                    trigger,
                )));
                Ok(true)
            }
            NodeStart::FlowSequence => {
                Self::advance_flow_indentation(&mut self.parser);
                self.frames.push(Frame::FlowSequence(FlowSequenceFrame::new(
                    anchor, tag,
                )));
                Ok(true)
            }
            NodeStart::FlowMap => {
                Self::advance_flow_indentation(&mut self.parser);
                self.frames
                    .push(Frame::FlowMap(FlowMapFrame::new(anchor, tag)));
                Ok(true)
            }
            NodeStart::QuotedScalar => {
                if let Some(event) = self.parser.parse_scalar_event(
                    first_indent_count,
                    rest_indent_count,
                    anchor,
                    tag,
                    mode == NodeMode::ExplicitKey,
                    scalar_start,
                    scalar_end,
                )? {
                    self.parser.push_event(event);
                }
                let parent_expects_key_separator = matches!(
                    self.frames.last(),
                    Some(Frame::BlockMap(frame))
                        if matches!(
                            frame.stage,
                            BlockMapStage::AwaitImplicitKey { .. }
                                | BlockMapStage::AwaitExplicitKey { .. }
                        )
                );
                if mode == NodeMode::Normal && !parent_expects_key_separator {
                    self.parser.expect_flow_end_separation()?;
                }
                Ok(false)
            }
            NodeStart::PlainScalar => {
                if let Some(event) = self.parser.parse_scalar_event(
                    first_indent_count,
                    rest_indent_count,
                    anchor,
                    tag,
                    mode == NodeMode::ExplicitKey,
                    scalar_start,
                    scalar_end,
                )? {
                    self.parser.push_event(event);
                }
                Ok(false)
            }
            NodeStart::TabsConsumed => self.start_node(
                0,
                0,
                anchor,
                tag,
                mode,
                scalar_start,
                scalar_end,
            ),
            NodeStart::Empty => {
                let pos = self.parser.scanner.done_pos;
                self.parser.push_event(YamlEvent::Scalar(
                    anchor,
                    tag,
                    String::new(),
                    YamlScalarStyle::Plain,
                    pos,
                    pos,
                ));
                Ok(false)
            }
            NodeStart::Alias => {
                let indent_count = self
                    .parser
                    .scanner
                    .peek_line()
                    .map(|line| line.chars().take_while(|c| *c == ' ').count())
                    .unwrap_or(0);
                self.parser.scanner.advance(indent_count);
                if anchor.is_some() || tag.is_some() {
                    return Err(Error::new(
                        ErrorKind::InvalidAnchor,
                        "Alias cannot carry node properties".to_string(),
                        self.parser.scanner.next_pos,
                        self.parser.scanner.next_pos,
                    ));
                }
                let name = self.parser.handle_alias()?;
                let pos = self.parser.scanner.next_pos;
                self.parser.push_event(YamlEvent::Alias(name, pos));
                self.parser.skip_comment_and_empty_lines();
                Ok(false)
            }
            NodeStart::Properties => {
                let indent_count = self
                    .parser
                    .scanner
                    .peek_line()
                    .map(|line| line.chars().take_while(|c| *c == ' ').count())
                    .unwrap_or(0);
                self.parser.scanner.advance(indent_count);
                match self.parser.parse_block_node_prefix(anchor, tag)? {
                    BlockNodePrefix::Content {
                        first_indent_count: next_first_indent_count,
                        rest_indent_count: next_rest_indent_count,
                        anchor: next_anchor,
                        tag: next_tag,
                        same_line,
                        property_start,
                        anchor_was_first,
                    } => {
                        if mode == NodeMode::ImplicitKey && !same_line {
                            return Err(Error::new(
                                ErrorKind::InvalidImplicitKey,
                                "A tagged or anchored mapping key must have \
                                 content or a ':' on the same line"
                                    .to_string(),
                                self.parser.scanner.next_pos,
                                self.parser.scanner.next_pos,
                            ));
                        }
                        let nested_properties = if !same_line {
                            self.parser
                                .scanner
                                .peek_line()
                                .map(|line| {
                                    let trimmed = line.trim_start_matches(' ');
                                    trimmed.starts_with('&')
                                        || trimmed.starts_with('!')
                                })
                                .unwrap_or(false)
                        } else {
                            false
                        };
                        if nested_properties {
                            let inner_start_pos = self.parser.scanner.next_pos;
                            let inner = self
                                .parser
                                .parse_block_node_prefix(None, None)?;
                            if let BlockNodePrefix::Content {
                                first_indent_count: inner_first_indent_count,
                                rest_indent_count: inner_rest_indent_count,
                                anchor: inner_anchor,
                                tag: inner_tag,
                                same_line: true,
                                property_start: inner_property_start,
                                anchor_was_first: inner_anchor_was_first,
                            } = inner
                                && let NodeStart::BlockMap { trigger, .. } =
                                    self.parser.classify_node_start(
                                        inner_first_indent_count,
                                        inner_rest_indent_count,
                                    )?
                            {
                                self.frames.push(Frame::BlockMap(
                                    BlockMapFrame::with_properties(
                                        first_indent_count,
                                        rest_indent_count,
                                        trigger,
                                        next_anchor,
                                        next_tag,
                                        inner_anchor,
                                        inner_tag,
                                        inner_start_pos,
                                        Some(inner_property_start),
                                        inner_anchor_was_first,
                                    ),
                                ));
                                return Ok(true);
                            }
                            return Err(Error::new(
                                ErrorKind::Bug,
                                "nested node properties did not lead to a \
                                 block mapping"
                                    .to_string(),
                                self.parser.scanner.next_pos,
                                self.parser.scanner.next_pos,
                            ));
                        }
                        let same_line_map_trigger = if same_line
                            && mode != NodeMode::ImplicitKey
                        {
                            if self.parser.scanner.peek_char() == Some(':') {
                                Some(BlockMapTrigger::Separator)
                            } else if self
                                .parser
                                .scanner
                                .peek_line()
                                .map(|line| {
                                    let trimmed = line.trim_start_matches(' ');
                                    (trimmed.starts_with('\'')
                                        || trimmed.starts_with('"'))
                                        && quoted_scalar_is_key(trimmed)
                                })
                                .unwrap_or(false)
                            {
                                Some(BlockMapTrigger::QuotedKey)
                            } else if let NodeStart::BlockMap {
                                trigger, ..
                            } = self.parser.classify_node_start(
                                next_first_indent_count,
                                next_rest_indent_count,
                            )? {
                                Some(trigger)
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if let Some(trigger) = same_line_map_trigger {
                            self.frames.push(Frame::BlockMap(
                                BlockMapFrame::with_first_key_props(
                                    first_indent_count,
                                    rest_indent_count,
                                    trigger,
                                    next_anchor,
                                    next_tag,
                                    node_start_pos,
                                    property_start,
                                    anchor_was_first,
                                ),
                            ));
                            return Ok(true);
                        }
                        first_indent_count = next_first_indent_count;
                        rest_indent_count = next_rest_indent_count;
                        anchor = next_anchor;
                        tag = next_tag;
                        self.start_node(
                            first_indent_count,
                            rest_indent_count,
                            anchor,
                            tag,
                            mode,
                            scalar_start,
                            scalar_end,
                        )
                    }
                    BlockNodePrefix::Empty { anchor, tag, pos } => {
                        self.parser.push_event(YamlEvent::Scalar(
                            anchor,
                            tag,
                            String::new(),
                            YamlScalarStyle::Plain,
                            pos,
                            pos,
                        ));
                        Ok(false)
                    }
                }
            }
        }
    }

    fn drain_parser_events(&mut self) {
        let events = self.parser.take_all_events();
        self.pending.extend(events);
    }

    fn start_flow_node(
        &mut self,
        anchor: Option<String>,
        tag: Option<String>,
    ) -> Result<bool, Error> {
        let (anchor, tag) =
            self.parser.parse_flow_node_properties(anchor, tag)?;
        match self.parser.scanner.peek_char() {
            Some('[') => {
                self.frames.push(Frame::FlowSequence(FlowSequenceFrame::new(
                    anchor, tag,
                )));
                Ok(true)
            }
            Some('{') => {
                self.frames
                    .push(Frame::FlowMap(FlowMapFrame::new(anchor, tag)));
                Ok(true)
            }
            Some('*') => {
                if anchor.is_some() || tag.is_some() {
                    return Err(Error::new(
                        ErrorKind::InvalidAnchor,
                        "Alias cannot carry node properties".to_string(),
                        self.parser.scanner.next_pos,
                        self.parser.scanner.next_pos,
                    ));
                }
                let name = self.parser.handle_alias()?;
                let pos = self.parser.scanner.next_pos;
                self.parser.push_event(YamlEvent::Alias(name, pos));
                Ok(false)
            }
            Some(',') | Some(']') | Some('}') | None => {
                let pos = self.parser.scanner.next_pos;
                self.parser.push_event(YamlEvent::Scalar(
                    anchor,
                    tag,
                    String::new(),
                    YamlScalarStyle::Plain,
                    pos,
                    pos,
                ));
                Ok(false)
            }
            Some('\'') | Some('"') | Some(_) => {
                let event = self.parser.parse_flow_scalar_event(anchor, tag)?;
                self.parser.push_event(event);
                Ok(false)
            }
        }
    }

    fn advance_flow_indentation(parser: &mut YamlParser<'_>) {
        let leading_spaces = parser
            .scanner
            .peek_line()
            .map(|line| line.chars().take_while(|c| *c == ' ').count())
            .unwrap_or(0);
        parser.scanner.advance(leading_spaces);
    }
}

pub(crate) fn parse_to_events(
    input: &str,
    max_depth: usize,
) -> Result<Vec<YamlEvent>, Error> {
    let mut parser = StreamingParser::new(input, max_depth)?;
    let mut events = Vec::new();
    while let Some(event) = parser.next_event()? {
        events.push(event);
    }
    Ok(events)
}

pub(crate) struct ParsedDocument {
    pub(crate) events: Vec<YamlEvent>,
    pub(crate) consumed: usize,
    pub(crate) next_line: usize,
    pub(crate) terminated: bool,
}

pub(crate) fn parse_first_document(
    input: &str,
    max_depth: usize,
    start_line: usize,
) -> Result<Option<ParsedDocument>, Error> {
    let mut parser = StreamingParser::new_at(input, max_depth, start_line)?;
    let mut events = Vec::new();
    loop {
        match parser.next_event()? {
            Some(YamlEvent::StreamStart) => {}
            Some(YamlEvent::StreamEnd) | None => return Ok(None),
            Some(event) => {
                let document_end = matches!(event, YamlEvent::DocumentEnd(..));
                events.push(event);
                if document_end {
                    return Ok(Some(ParsedDocument {
                        events,
                        consumed: parser.parser.offset(),
                        next_line: parser.parser.current_line(),
                        terminated: parser.parser.is_doc_terminated(),
                    }));
                }
            }
        }
    }
}

#[derive(Debug)]
enum Frame {
    BlockSequence(BlockSequenceFrame),
    BlockMap(BlockMapFrame),
    FlowSequence(FlowSequenceFrame),
    FlowMap(FlowMapFrame),
}

impl Frame {
    fn is_flow(&self) -> bool {
        matches!(self, Self::FlowSequence(_) | Self::FlowMap(_))
    }

    fn step(
        &mut self,
        parser: &mut YamlParser<'_>,
    ) -> Result<FrameAction, Error> {
        match self {
            Self::BlockSequence(frame) => frame.step(parser),
            Self::BlockMap(frame) => frame.step(parser),
            Self::FlowSequence(frame) => frame.step(parser),
            Self::FlowMap(frame) => frame.step(parser),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameState {
    Scan,
    AwaitChild,
}

#[derive(Debug)]
enum FrameAction {
    Continue,
    NeedChild(NodeArgs),
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeMode {
    Normal,
    ImplicitKey,
    ExplicitKey,
    Flow,
}

#[derive(Debug)]
struct NodeArgs {
    first_indent_count: usize,
    rest_indent_count: usize,
    anchor: Option<String>,
    tag: Option<String>,
    mode: NodeMode,
    scalar_start: Option<YamlPosition>,
    scalar_end: Option<YamlPosition>,
}

#[derive(Debug)]
struct BlockSequenceFrame {
    state: FrameState,
    indent_count: usize,
    saved_block_indent: Option<usize>,
    saved_seq_entry_indent: Option<usize>,
    entry_indent: Option<usize>,
    anchor: Option<String>,
    tag: Option<String>,
    started: bool,
}

impl BlockSequenceFrame {
    fn new(
        indent_count: usize,
        anchor: Option<String>,
        tag: Option<String>,
    ) -> Self {
        Self {
            state: FrameState::Scan,
            indent_count,
            saved_block_indent: None,
            saved_seq_entry_indent: None,
            entry_indent: None,
            anchor,
            tag,
            started: false,
        }
    }

    fn step(
        &mut self,
        parser: &mut YamlParser<'_>,
    ) -> Result<FrameAction, Error> {
        if !self.started {
            self.saved_block_indent = parser.block_indent;
            self.saved_seq_entry_indent = parser.seq_entry_indent;
            parser.block_indent = Some(self.indent_count);
            parser.seq_entry_indent = None;
            parser.push_event(YamlEvent::SequenceStart(
                self.anchor.take(),
                self.tag.take(),
                YamlCollectionStyle::Block,
                parser.scanner.next_pos,
            ));
            parser.push_state(YamlState::InBlockSequnce);
            self.started = true;
            return Ok(FrameAction::Continue);
        }

        if self.state == FrameState::AwaitChild {
            self.state = FrameState::Scan;
            return Ok(FrameAction::Continue);
        }

        while let Some(line) = parser.scanner.peek_line() {
            if line.chars().all(|c| matches!(c, ' ' | '\t' | '\r' | '\n')) {
                parser.scanner.next_line();
                continue;
            }
            let cur_indent = line.chars().take_while(|c| *c == ' ').count();
            let at_line_start = parser.scanner.done_pos.column == 0
                || parser.scanner.done_pos.line != parser.scanner.next_pos.line
                || matches!(
                    parser.scanner.peek_char(),
                    None | Some('\n') | Some('\r')
                );
            if at_line_start && cur_indent < self.indent_count {
                return self.finish(parser);
            }
            let trimmed = line.trim_start_matches(' ');
            if at_line_start && (trimmed.starts_with("- ") || trimmed == "-") {
                match self.entry_indent {
                    Some(previous) if cur_indent != previous => {
                        return self.finish(parser);
                    }
                    None => self.entry_indent = Some(cur_indent),
                    _ => {}
                }
                parser.seq_entry_indent = self.entry_indent;
            }
            if trimmed.starts_with('#')
                && parser.scanner.done_pos.line != parser.scanner.next_pos.line
            {
                parser.scanner.advance_till_linebreak();
                continue;
            }
            if is_document_end_marker(line) || is_document_start_marker(line) {
                return self.finish(parser);
            }
            if trimmed.starts_with(':')
                && (trimmed == ":"
                    || trimmed.starts_with(": ")
                    || trimmed.starts_with(":\t")
                    || trimmed.starts_with(":#"))
            {
                return self.finish(parser);
            }
            if trimmed == "-" {
                parser.scanner.next_line();
                if let Some(next_line) = parser.scanner.peek_line() {
                    let next_indent =
                        next_line.chars().take_while(|c| *c == ' ').count();
                    return Ok(FrameAction::NeedChild(NodeArgs {
                        first_indent_count: next_indent,
                        rest_indent_count: next_indent,
                        anchor: None,
                        tag: None,
                        mode: NodeMode::Normal,
                        scalar_start: None,
                        scalar_end: None,
                    }));
                } else if parser.scanner.remains().is_empty() {
                    let pos = parser.scanner.done_pos;
                    parser.push_event(YamlEvent::Scalar(
                        None,
                        None,
                        String::new(),
                        YamlScalarStyle::Plain,
                        pos,
                        pos,
                    ));
                }
                return Ok(FrameAction::Continue);
            }
            if trimmed.starts_with("- ") || trimmed.starts_with("-\t") {
                let tab_after_dash = trimmed.starts_with("-\t");
                parser.scanner.advance(cur_indent + 2);
                parser.skip_block_indicator_separation(tab_after_dash)?;
                if parser.scanner.peek_char() == Some('#') {
                    let sequence_indent =
                        parser.block_indent.unwrap_or(cur_indent);
                    let mut rest = parser.scanner.remains();
                    let mut next_indent = None;
                    loop {
                        let line = rest
                            .split_once(['\n', '\r'])
                            .map(|(s, _)| s)
                            .unwrap_or(rest);
                        let trimmed = line.trim_start_matches([' ', '\t']);
                        if trimmed.is_empty() || trimmed.starts_with('#') {
                            match rest.find(['\n', '\r']) {
                                Some(index) => {
                                    rest = &rest[index + 1..];
                                    if rest.starts_with('\n') {
                                        rest = &rest[1..];
                                    }
                                }
                                None => break,
                            }
                            continue;
                        }
                        next_indent = Some(
                            line.chars().take_while(|c| *c == ' ').count(),
                        );
                        break;
                    }
                    if let Some(indent) = next_indent
                        && indent > sequence_indent
                    {
                        while !matches!(
                            parser.scanner.peek_char(),
                            None | Some('\n') | Some('\r')
                        ) {
                            parser.scanner.next_char();
                        }
                        parser.scanner.next_char();
                        parser.skip_comment_and_empty_lines();
                        return Ok(FrameAction::NeedChild(NodeArgs {
                            first_indent_count: indent,
                            rest_indent_count: indent,
                            anchor: None,
                            tag: None,
                            mode: NodeMode::Normal,
                            scalar_start: None,
                            scalar_end: None,
                        }));
                    } else {
                        while !matches!(
                            parser.scanner.peek_char(),
                            None | Some('\n') | Some('\r')
                        ) {
                            parser.scanner.next_char();
                        }
                        parser.scanner.next_char();
                        let pos = parser.scanner.done_pos;
                        parser.push_event(YamlEvent::Scalar(
                            None,
                            None,
                            String::new(),
                            YamlScalarStyle::Plain,
                            pos,
                            pos,
                        ));
                    }
                } else {
                    let entry_floor =
                        parser.block_indent.unwrap_or(cur_indent) + 1;
                    return Ok(FrameAction::NeedChild(NodeArgs {
                        first_indent_count: 0,
                        rest_indent_count: entry_floor,
                        anchor: None,
                        tag: None,
                        mode: NodeMode::Normal,
                        scalar_start: None,
                        scalar_end: None,
                    }));
                }
                return Ok(FrameAction::Continue);
            }
            if trimmed.is_empty() {
                parser.scanner.next_line();
                continue;
            }
            return self.finish(parser);
        }
        self.finish(parser)
    }

    fn finish(
        &self,
        parser: &mut YamlParser<'_>,
    ) -> Result<FrameAction, Error> {
        parser.push_event(YamlEvent::SequenceEnd(parser.scanner.done_pos));
        parser.pop_state();
        parser.block_indent = self.saved_block_indent;
        parser.seq_entry_indent = self.saved_seq_entry_indent;
        Ok(FrameAction::Done)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockMapStage {
    NeedKey,
    AwaitImplicitKey {
        key_indent: usize,
        start_remaining_chars: usize,
    },
    AwaitExplicitKey {
        key_column: usize,
        indicator_line: usize,
    },
    NeedCompactValue {
        key_column: usize,
    },
    AwaitCompactValue,
    AwaitValue,
}

#[derive(Debug)]
struct BlockMapFrame {
    stage: BlockMapStage,
    first_indent_count: usize,
    rest_indent_count: usize,
    saved_block_indent: Option<usize>,
    saved_map_key_indent: Option<usize>,
    value_first_indent_count: usize,
    value_rest_indent_count: usize,
    is_first_line: bool,
    anchor: Option<String>,
    tag: Option<String>,
    start_pos: Option<YamlPosition>,
    first_key_props: Option<(Option<String>, Option<String>)>,
    first_key_start: Option<YamlPosition>,
    inline_first_key: bool,
    started: bool,
}

impl BlockMapFrame {
    fn new(
        first_indent_count: usize,
        rest_indent_count: usize,
        anchor: Option<String>,
        tag: Option<String>,
        _trigger: BlockMapTrigger,
    ) -> Self {
        Self {
            stage: BlockMapStage::NeedKey,
            first_indent_count,
            rest_indent_count,
            saved_block_indent: None,
            saved_map_key_indent: None,
            value_first_indent_count: first_indent_count,
            value_rest_indent_count: first_indent_count,
            is_first_line: true,
            anchor,
            tag,
            start_pos: None,
            first_key_props: None,
            first_key_start: None,
            inline_first_key: false,
            started: false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn with_first_key_props(
        first_indent_count: usize,
        rest_indent_count: usize,
        trigger: BlockMapTrigger,
        key_anchor: Option<String>,
        key_tag: Option<String>,
        start_pos: YamlPosition,
        key_start: YamlPosition,
        anchor_was_first: bool,
    ) -> Self {
        Self::with_properties(
            first_indent_count,
            rest_indent_count,
            trigger,
            None,
            None,
            key_anchor,
            key_tag,
            start_pos,
            Some(key_start),
            anchor_was_first,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_properties(
        first_indent_count: usize,
        rest_indent_count: usize,
        trigger: BlockMapTrigger,
        map_anchor: Option<String>,
        map_tag: Option<String>,
        key_anchor: Option<String>,
        key_tag: Option<String>,
        start_pos: YamlPosition,
        key_start: Option<YamlPosition>,
        anchor_was_first: bool,
    ) -> Self {
        let mut frame = Self::new(
            first_indent_count,
            rest_indent_count,
            map_anchor,
            map_tag,
            trigger,
        );
        frame.first_key_props = Some((key_anchor, key_tag));
        frame.first_key_start = key_start.map(|mut pos| {
            if matches!(trigger, BlockMapTrigger::QuotedKey) && anchor_was_first
            {
                pos.column = pos.column.saturating_add(1);
            }
            pos
        });
        frame.start_pos = Some(start_pos);
        frame.inline_first_key = true;
        frame
    }

    fn step(
        &mut self,
        parser: &mut YamlParser<'_>,
    ) -> Result<FrameAction, Error> {
        if !self.started {
            self.saved_block_indent = parser.block_indent;
            self.saved_map_key_indent = parser.map_key_indent;
            parser.block_indent = Some(self.rest_indent_count);
            parser.map_key_indent = None;
            parser.push_event(YamlEvent::MapStart(
                self.anchor.take(),
                self.tag.take(),
                YamlCollectionStyle::Block,
                self.start_pos.take().unwrap_or(parser.scanner.next_pos),
            ));
            parser.push_state(YamlState::InBlockMapKey);
            self.started = true;
            return Ok(FrameAction::Continue);
        }

        match self.stage {
            BlockMapStage::AwaitValue => {
                parser.pop_state();
                parser.push_state(YamlState::InBlockMapKey);
                self.stage = BlockMapStage::NeedKey;
                return Ok(FrameAction::Continue);
            }
            BlockMapStage::AwaitImplicitKey {
                key_indent,
                start_remaining_chars,
            } => {
                while parser.scanner.peek_char() == Some(' ') {
                    parser.scanner.next_char();
                }
                if parser.scanner.peek_char() != Some(':') {
                    if let Some(line) = parser.scanner.peek_line()
                        && (line.starts_with("- ")
                            || line == "-"
                            || line.starts_with("-\t"))
                    {
                        return Err(Error::new(
                            ErrorKind::InvalidPlainScalarStart,
                            "Plain scalar should not start with '- '"
                                .to_string(),
                            parser.scanner.next_pos,
                            parser.scanner.next_pos,
                        ));
                    }
                    return Err(Error::new(
                        ErrorKind::InvalidImplicitKey,
                        "Expecting ':' after the mapping key".to_string(),
                        parser.scanner.next_pos,
                        parser.scanner.next_pos,
                    ));
                }
                let consumed_chars = start_remaining_chars
                    .saturating_sub(parser.scanner.remains().chars().count());
                parser.check_implicit_key_length(
                    consumed_chars.saturating_sub(key_indent),
                )?;
                return self.start_value(parser, key_indent, false);
            }
            BlockMapStage::AwaitExplicitKey {
                key_column,
                indicator_line,
            } => {
                while matches!(
                    parser.scanner.peek_char(),
                    Some(' ') | Some('\t')
                ) {
                    parser.scanner.next_char();
                }
                let same_line_colon = parser.scanner.peek_char() == Some(':')
                    && parser.scanner.next_pos.line == indicator_line;
                if same_line_colon {
                    let key_events = parser.end_event_capture();
                    parser.push_event(YamlEvent::MapStart(
                        None,
                        None,
                        YamlCollectionStyle::Block,
                        parser.scanner.next_pos,
                    ));
                    parser.emit_events(key_events);
                    self.stage = BlockMapStage::NeedCompactValue { key_column };
                    return Ok(FrameAction::Continue);
                }
                parser.skip_comment_and_empty_lines();
                let key_events = parser.end_event_capture();
                parser.emit_events(key_events);
                if parser.scanner.peek_char() == Some(':')
                    && parser.scanner.next_pos.column == key_column + 1
                {
                    return self.start_value(parser, key_column, true);
                }
                let pos = parser.scanner.done_pos;
                parser.push_event(YamlEvent::Scalar(
                    None,
                    None,
                    String::new(),
                    YamlScalarStyle::Plain,
                    pos,
                    pos,
                ));
                parser.pop_state();
                parser.push_state(YamlState::InBlockMapKey);
                self.stage = BlockMapStage::NeedKey;
                return Ok(FrameAction::Continue);
            }
            BlockMapStage::NeedCompactValue { key_column } => {
                parser.pop_state();
                parser.push_state(YamlState::InBlockMapValue);
                let value =
                    self.parse_value_prefix(parser, key_column, true)?;
                match value {
                    Some(args) => {
                        self.stage = BlockMapStage::AwaitCompactValue;
                        return Ok(FrameAction::NeedChild(args));
                    }
                    None => {
                        parser.push_event(YamlEvent::MapEnd(
                            parser.scanner.done_pos,
                        ));
                        let pos = parser.scanner.done_pos;
                        parser.push_event(YamlEvent::Scalar(
                            None,
                            None,
                            String::new(),
                            YamlScalarStyle::Plain,
                            pos,
                            pos,
                        ));
                        parser.pop_state();
                        parser.push_state(YamlState::InBlockMapKey);
                        self.stage = BlockMapStage::NeedKey;
                        return Ok(FrameAction::Continue);
                    }
                }
            }
            BlockMapStage::AwaitCompactValue => {
                parser.push_event(YamlEvent::MapEnd(parser.scanner.done_pos));
                let pos = parser.scanner.done_pos;
                parser.push_event(YamlEvent::Scalar(
                    None,
                    None,
                    String::new(),
                    YamlScalarStyle::Plain,
                    pos,
                    pos,
                ));
                parser.pop_state();
                parser.push_state(YamlState::InBlockMapKey);
                self.stage = BlockMapStage::NeedKey;
                return Ok(FrameAction::Continue);
            }
            BlockMapStage::NeedKey => {}
        }

        let Some(line) = parser.scanner.peek_line() else {
            return self.finish(parser);
        };
        if line.chars().all(|c| matches!(c, ' ' | '\t' | '\r' | '\n')) {
            parser.scanner.next_line();
            return Ok(FrameAction::Continue);
        }
        let physical_indent = line.chars().take_while(|c| *c == ' ').count();
        let mut cur_indent = physical_indent;
        let desired_indent_count = if self.is_first_line {
            self.is_first_line = false;
            if parser.scanner.done_pos.line == parser.scanner.next_pos.line {
                cur_indent = self.first_indent_count;
            }
            self.first_indent_count
        } else {
            self.rest_indent_count
        };
        if cur_indent < desired_indent_count {
            return self.finish(parser);
        }

        let trimmed_line = line.trim_start_matches(' ');
        if trimmed_line.starts_with('#') {
            parser.scanner.advance_till_linebreak();
            return Ok(FrameAction::Continue);
        }
        if is_document_end_marker(line) || is_document_start_marker(line) {
            return self.finish(parser);
        }
        if !parser.cur_state().is_block_map_key() {
            parser.push_state(YamlState::InBlockMapKey);
        }
        if let Some(key_indent) = parser.map_key_indent {
            if cur_indent != key_indent {
                return Err(Error::new(
                    ErrorKind::LessIndentedWithoutParent,
                    format!(
                        "A block mapping key must sit at column {key_indent} \
                         like the first key, but got: {line}"
                    ),
                    parser.scanner.next_pos,
                    parser.scanner.next_pos,
                ));
            }
        } else {
            parser.map_key_indent = Some(if self.inline_first_key {
                cur_indent
            } else if parser.scanner.done_pos.line
                == parser.scanner.next_pos.line
            {
                parser.scanner.next_pos.column.saturating_sub(1)
            } else {
                cur_indent
            });
            self.inline_first_key = false;
        }
        if trimmed_line.starts_with('\t')
            && tab_content_is_block_node(trimmed_line.trim_start_matches('\t'))
        {
            return Err(Error::new(
                ErrorKind::InvalidStartOfToken,
                "Tab(\\t) cannot be used as indentation in a mapping key"
                    .to_string(),
                parser.scanner.next_pos,
                parser.scanner.next_pos,
            ));
        }

        let key_column = parser.map_key_indent.unwrap_or(cur_indent);
        if trimmed_line.starts_with("::") {
            let start = parser.scanner.next_pos;
            parser.scanner.advance(physical_indent.saturating_add(1));
            parser.push_event(YamlEvent::Scalar(
                None,
                None,
                ":".to_string(),
                YamlScalarStyle::Plain,
                start,
                YamlPosition::new(start.line, start.column.saturating_sub(1)),
            ));
            self.stage = BlockMapStage::AwaitImplicitKey {
                key_indent: key_column,
                start_remaining_chars: parser.scanner.remains().chars().count(),
            };
            return Ok(FrameAction::Continue);
        }
        if trimmed_line.starts_with('%') {
            return Err(Error::new(
                ErrorKind::InvalidPlainScalarStart,
                "Plain scalar should not start with '% '".to_string(),
                parser.scanner.next_pos,
                parser.scanner.next_pos,
            ));
        }
        if trimmed_line == ":"
            || trimmed_line.starts_with(": ")
            || trimmed_line.starts_with(":\t")
            || trimmed_line.starts_with(":#")
        {
            parser.scanner.advance(physical_indent);
            let pos = parser.scanner.next_pos;
            let (anchor, tag) =
                self.first_key_props.take().unwrap_or((None, None));
            self.first_key_start = None;
            let end = if anchor.is_some() {
                YamlPosition::new(pos.line, pos.column.saturating_sub(1))
            } else {
                pos
            };
            parser.push_event(YamlEvent::Scalar(
                anchor,
                tag,
                String::new(),
                YamlScalarStyle::Plain,
                pos,
                end,
            ));
            return self.start_value(parser, key_column, false);
        }

        if trimmed_line == "?"
            || trimmed_line.starts_with("? ")
            || trimmed_line.starts_with("?\t")
        {
            let explicit_line = parser.scanner.next_pos.line;
            parser.begin_event_capture();
            let explicit_end_column = parser
                .scanner
                .next_pos
                .column
                .saturating_add(line.chars().count());
            parser.scanner.advance(physical_indent);
            parser.scanner.next_char();
            parser.skip_block_indicator_separation(
                trimmed_line.starts_with("?\t"),
            )?;
            parser.skip_comment_and_empty_lines();
            parser.pop_state();
            parser.push_state(YamlState::InBlockMapKey);
            let (first_indent_count, rest_indent_count) =
                if parser.scanner.done_pos.line == parser.scanner.next_pos.line
                {
                    (0, parser.block_indent.unwrap_or(0).saturating_add(1))
                } else if let Some(next_line) = parser.scanner.peek_line() {
                    let indent =
                        next_line.chars().take_while(|c| *c == ' ').count();
                    (indent, indent)
                } else {
                    (0, 0)
                };
            let empty_key_start = if parser.scanner.done_pos.line
                != parser.scanner.next_pos.line
                && parser
                    .scanner
                    .peek_line()
                    .map(|line| line.trim_start_matches(' ').starts_with(':'))
                    .unwrap_or(false)
            {
                Some(YamlPosition::new(explicit_line, explicit_end_column))
            } else {
                None
            };
            self.stage = BlockMapStage::AwaitExplicitKey {
                key_column,
                indicator_line: explicit_line,
            };
            return Ok(FrameAction::NeedChild(NodeArgs {
                first_indent_count,
                rest_indent_count,
                anchor: None,
                tag: None,
                mode: NodeMode::ExplicitKey,
                scalar_start: empty_key_start,
                scalar_end: Some(YamlPosition::new(
                    explicit_line,
                    explicit_end_column,
                )),
            }));
        }

        let start_remaining_chars = parser.scanner.remains().chars().count();
        self.stage = BlockMapStage::AwaitImplicitKey {
            key_indent: key_column,
            start_remaining_chars,
        };
        let (anchor, tag) = self.first_key_props.take().unwrap_or((None, None));
        let starts_mid_line = parser.scanner.done_pos.line
            == parser.scanner.next_pos.line
            && parser.scanner.next_pos.column > 1;
        Ok(FrameAction::NeedChild(NodeArgs {
            first_indent_count: if starts_mid_line {
                0
            } else {
                desired_indent_count
            },
            rest_indent_count: if starts_mid_line {
                0
            } else {
                desired_indent_count
            },
            anchor,
            tag,
            mode: NodeMode::ImplicitKey,
            scalar_start: self.first_key_start.take(),
            scalar_end: None,
        }))
    }

    fn start_value(
        &mut self,
        parser: &mut YamlParser<'_>,
        key_indent: usize,
        explicit: bool,
    ) -> Result<FrameAction, Error> {
        parser.pop_state();
        parser.push_state(YamlState::InBlockMapValue);
        let saved = parser.in_explicit_value;
        parser.in_explicit_value = explicit;
        let value =
            self.parse_value_prefix_with_mode(parser, key_indent, explicit);
        parser.in_explicit_value = saved;
        match value? {
            Some(args) => {
                self.stage = BlockMapStage::AwaitValue;
                Ok(FrameAction::NeedChild(args))
            }
            None => {
                parser.pop_state();
                parser.push_state(YamlState::InBlockMapKey);
                self.stage = BlockMapStage::NeedKey;
                Ok(FrameAction::Continue)
            }
        }
    }

    fn parse_value_prefix_with_mode(
        &mut self,
        parser: &mut YamlParser<'_>,
        key_indent: usize,
        explicit: bool,
    ) -> Result<Option<NodeArgs>, Error> {
        self.parse_value_prefix(parser, key_indent, explicit)
    }

    fn parse_value_prefix(
        &mut self,
        parser: &mut YamlParser<'_>,
        key_indent: usize,
        explicit: bool,
    ) -> Result<Option<NodeArgs>, Error> {
        if parser.scanner.peek_char() != Some(':') {
            return Err(Error::new(
                ErrorKind::InvalidImplicitKey,
                "Expecting ':' after the mapping key".to_string(),
                parser.scanner.next_pos,
                parser.scanner.next_pos,
            ));
        }
        parser.scanner.next_char();
        let empty_value_pos = parser.scanner.next_pos;
        let at_line_end = matches!(
            parser.scanner.peek_char(),
            None | Some('\n') | Some('\r')
        );
        if at_line_end {
            parser.scanner.next_char();
            parser.skip_comment_and_empty_lines();
            let Some(next_line) = parser.scanner.peek_line() else {
                let pos = empty_value_pos;
                parser.push_event(YamlEvent::Scalar(
                    None,
                    None,
                    String::new(),
                    YamlScalarStyle::Plain,
                    pos,
                    pos,
                ));
                return Ok(None);
            };
            let next_indent =
                next_line.chars().take_while(|c| *c == ' ').count();
            let next_trimmed = next_line.trim_start_matches([' ', '\t']);
            let is_seq = next_trimmed == "-" || next_trimmed.starts_with("- ");
            if next_indent < key_indent
                || (next_indent == key_indent && !is_seq)
            {
                let pos = parser.scanner.done_pos;
                parser.push_event(YamlEvent::Scalar(
                    None,
                    None,
                    String::new(),
                    YamlScalarStyle::Plain,
                    pos,
                    pos,
                ));
                return Ok(None);
            }
            self.value_first_indent_count = next_indent;
            self.value_rest_indent_count = next_indent;
            return Ok(Some(NodeArgs {
                first_indent_count: next_indent,
                rest_indent_count: next_indent,
                anchor: None,
                tag: None,
                mode: NodeMode::Normal,
                scalar_start: None,
                scalar_end: None,
            }));
        }

        parser.skip_block_indicator_separation(false)?;
        if matches!(
            parser.scanner.peek_char(),
            None | Some('#') | Some('\n') | Some('\r')
        ) {
            parser.scanner.advance_till_linebreak();
            parser.skip_comment_and_empty_lines();
            let Some(next_line) = parser.scanner.peek_line() else {
                let pos = empty_value_pos;
                parser.push_event(YamlEvent::Scalar(
                    None,
                    None,
                    String::new(),
                    YamlScalarStyle::Plain,
                    pos,
                    pos,
                ));
                return Ok(None);
            };
            let next_indent =
                next_line.chars().take_while(|c| *c == ' ').count();
            let next_trimmed = next_line.trim_start_matches([' ', '\t']);
            let is_seq = next_trimmed == "-" || next_trimmed.starts_with("- ");
            if next_indent < key_indent
                || (next_indent == key_indent && !is_seq)
            {
                let pos = parser.scanner.done_pos;
                parser.push_event(YamlEvent::Scalar(
                    None,
                    None,
                    String::new(),
                    YamlScalarStyle::Plain,
                    pos,
                    pos,
                ));
                return Ok(None);
            }
            self.value_first_indent_count = next_indent;
            self.value_rest_indent_count = next_indent;
            return Ok(Some(NodeArgs {
                first_indent_count: next_indent,
                rest_indent_count: next_indent,
                anchor: None,
                tag: None,
                mode: NodeMode::Normal,
                scalar_start: None,
                scalar_end: None,
            }));
        }

        self.value_first_indent_count = 0;
        self.value_rest_indent_count = self.rest_indent_count + 1;
        if matches!(parser.scanner.peek_char(), Some('&') | Some('!')) {
            return Ok(Some(NodeArgs {
                first_indent_count: self.value_first_indent_count,
                rest_indent_count: self.value_rest_indent_count,
                anchor: None,
                tag: None,
                mode: NodeMode::Normal,
                scalar_start: None,
                scalar_end: None,
            }));
        }
        let value_start = parser.classify_node_start(
            self.value_first_indent_count,
            self.value_rest_indent_count,
        )?;
        if !explicit && matches!(value_start, NodeStart::BlockMap { .. }) {
            let line = parser.scanner.peek_line().unwrap_or_default();
            return Err(Error::new(
                ErrorKind::InvalidImplicitKey,
                format!(
                    "A block mapping cannot be the value of a mapping entry \
                     on the same line: {line}"
                ),
                parser.scanner.next_pos,
                parser.scanner.next_pos,
            ));
        }
        if !explicit && matches!(value_start, NodeStart::BlockSequence { .. }) {
            let line = parser.scanner.peek_line().unwrap_or_default();
            return Err(Error::new(
                ErrorKind::InvalidSequnceStartIndicator,
                format!(
                    "Block sequence entry is not allowed on the same line as \
                     a mapping key: {line}"
                ),
                parser.scanner.next_pos,
                parser.scanner.next_pos,
            ));
        }
        Ok(Some(NodeArgs {
            first_indent_count: self.value_first_indent_count,
            rest_indent_count: self.value_rest_indent_count,
            anchor: None,
            tag: None,
            mode: NodeMode::Normal,
            scalar_start: None,
            scalar_end: None,
        }))
    }

    fn finish(
        &self,
        parser: &mut YamlParser<'_>,
    ) -> Result<FrameAction, Error> {
        parser.push_event(YamlEvent::MapEnd(parser.scanner.done_pos));
        parser.pop_state();
        parser.block_indent = self.saved_block_indent;
        parser.map_key_indent = self.saved_map_key_indent;
        Ok(FrameAction::Done)
    }
}

#[derive(Debug)]
struct FlowSequenceFrame {
    anchor: Option<String>,
    tag: Option<String>,
    started: bool,
    flow_start_line: usize,
    stage: FlowSequenceStage,
}

#[derive(Debug)]
enum FlowSequenceStage {
    NeedEntry,
    AwaitImplicitKey {
        start_line: usize,
        start_remaining_chars: usize,
    },
    AwaitExplicitKey,
    NeedValue,
    AwaitValue,
    AfterEntry,
}

impl FlowSequenceFrame {
    fn new(anchor: Option<String>, tag: Option<String>) -> Self {
        Self {
            anchor,
            tag,
            started: false,
            flow_start_line: 0,
            stage: FlowSequenceStage::NeedEntry,
        }
    }

    fn step(
        &mut self,
        parser: &mut YamlParser<'_>,
    ) -> Result<FrameAction, Error> {
        if !self.started {
            let start_pos = parser.scanner.next_pos;
            parser.scanner.next_char();
            parser.push_event(YamlEvent::SequenceStart(
                self.anchor.take(),
                self.tag.take(),
                YamlCollectionStyle::Flow,
                start_pos,
            ));
            parser.push_state(YamlState::InFlowSequnce);
            self.flow_start_line = parser.scanner.done_pos.line;
            parser.check_flow_line_start()?;
            parser.scanner.skip_flow_separation();
            self.started = true;
            return Ok(FrameAction::Continue);
        }

        match self.stage {
            FlowSequenceStage::AwaitImplicitKey {
                start_line,
                start_remaining_chars,
            } => {
                parser.scanner.skip_flow_separation();
                if parser.scanner.peek_char() == Some(':') {
                    if parser.scanner.next_pos.line != start_line {
                        return Err(Error::new(
                            ErrorKind::InvalidImplicitKey,
                            "Implicit mapping key must be contained in a \
                             single line"
                                .to_string(),
                            parser.scanner.next_pos,
                            parser.scanner.next_pos,
                        ));
                    }
                    parser.check_implicit_key_length(
                        start_remaining_chars.saturating_sub(
                            parser.scanner.remains().chars().count(),
                        ),
                    )?;
                    let key_events = parser.end_event_capture();
                    parser.push_event(YamlEvent::MapStart(
                        None,
                        None,
                        YamlCollectionStyle::Flow,
                        parser.scanner.next_pos,
                    ));
                    parser.emit_events(key_events);
                    parser.scanner.next_char();
                    self.stage = FlowSequenceStage::NeedValue;
                    return Ok(FrameAction::Continue);
                }
                let key_events = parser.end_event_capture();
                parser.emit_events(key_events);
                self.stage = FlowSequenceStage::AfterEntry;
                return Ok(FrameAction::Continue);
            }
            FlowSequenceStage::AwaitExplicitKey => {
                parser.scanner.skip_flow_separation();
                if parser.scanner.peek_char() == Some(':') {
                    parser.scanner.next_char();
                    self.stage = FlowSequenceStage::NeedValue;
                } else {
                    let pos = parser.scanner.next_pos;
                    parser.push_event(YamlEvent::Scalar(
                        None,
                        None,
                        String::new(),
                        YamlScalarStyle::Plain,
                        pos,
                        pos,
                    ));
                    parser
                        .push_event(YamlEvent::MapEnd(parser.scanner.done_pos));
                    self.stage = FlowSequenceStage::AfterEntry;
                }
                return Ok(FrameAction::Continue);
            }
            FlowSequenceStage::AwaitValue => {
                parser.push_event(YamlEvent::MapEnd(parser.scanner.done_pos));
                self.stage = FlowSequenceStage::AfterEntry;
                return Ok(FrameAction::Continue);
            }
            FlowSequenceStage::NeedValue => {
                parser.scanner.skip_flow_separation();
                if matches!(
                    parser.scanner.peek_char(),
                    Some(',') | Some(']') | Some('}') | None
                ) {
                    let pos = parser.scanner.next_pos;
                    parser.push_event(YamlEvent::Scalar(
                        None,
                        None,
                        String::new(),
                        YamlScalarStyle::Plain,
                        pos,
                        pos,
                    ));
                    parser
                        .push_event(YamlEvent::MapEnd(parser.scanner.done_pos));
                    self.stage = FlowSequenceStage::AfterEntry;
                    return Ok(FrameAction::Continue);
                }
                self.stage = FlowSequenceStage::AwaitValue;
                return Ok(FrameAction::NeedChild(NodeArgs {
                    first_indent_count: 0,
                    rest_indent_count: 0,
                    anchor: None,
                    tag: None,
                    mode: NodeMode::Flow,
                    scalar_start: None,
                    scalar_end: None,
                }));
            }
            FlowSequenceStage::AfterEntry => {
                parser.scanner.skip_flow_separation();
                match parser.scanner.peek_char() {
                    Some(',') => {
                        parser.scanner.next_char();
                        if parser.scanner.peek_char() == Some('#') {
                            return Err(Error::new(
                                ErrorKind::AmbiguityPlainScalar,
                                "Comment must be preceded by a space after \
                                 ',' in a flow sequence"
                                    .to_string(),
                                parser.scanner.next_pos,
                                parser.scanner.next_pos,
                            ));
                        }
                        parser.scanner.skip_flow_separation();
                        if parser.scanner.peek_char() == Some(']') {
                            parser.scanner.next_char();
                            parser.push_event(YamlEvent::SequenceEnd(
                                parser.scanner.done_pos,
                            ));
                            parser.pop_state();
                            return Ok(FrameAction::Done);
                        }
                        if parser.scanner.peek_char() == Some(',') {
                            return Err(Error::new(
                                ErrorKind::UnfinishedSequenceIndicator,
                                format!(
                                    "Expecting an entry after ',' in flow \
                                     sequence, but got: {:?}",
                                    parser.scanner.remains()
                                ),
                                parser.scanner.next_pos,
                                parser.scanner.next_pos,
                            ));
                        }
                        self.stage = FlowSequenceStage::NeedEntry;
                        return Ok(FrameAction::Continue);
                    }
                    Some(']') => {
                        parser.scanner.next_char();
                        parser.push_event(YamlEvent::SequenceEnd(
                            parser.scanner.done_pos,
                        ));
                        parser.pop_state();
                        return Ok(FrameAction::Done);
                    }
                    Some(c) => {
                        return Err(Error::new(
                            ErrorKind::UnfinishedSequenceIndicator,
                            format!(
                                "Expecting ',' or ']' in flow sequence, but \
                                 got '{c}'"
                            ),
                            parser.scanner.next_pos,
                            parser.scanner.next_pos,
                        ));
                    }
                    None => {
                        return Err(Error::new(
                            ErrorKind::UnfinishedSequenceIndicator,
                            "Unfinished flow sequence".to_string(),
                            parser.scanner.next_pos,
                            parser.scanner.next_pos,
                        ));
                    }
                }
            }
            FlowSequenceStage::NeedEntry => {}
        }

        parser.check_flow_line_start()?;
        parser.scanner.skip_flow_separation();
        if parser.scanner.peek_char() == Some(']') {
            parser.scanner.next_char();
            parser.push_event(YamlEvent::SequenceEnd(parser.scanner.done_pos));
            parser.pop_state();
            return Ok(FrameAction::Done);
        }
        if parser.scanner.peek_char() == Some(',') {
            return Err(Error::new(
                ErrorKind::UnfinishedSequenceIndicator,
                "A flow sequence entry may not start with ','".to_string(),
                parser.scanner.next_pos,
                parser.scanner.next_pos,
            ));
        }
        parser.check_flow_entry_indentation(self.flow_start_line)?;
        let explicit = parser.scanner.peek_char() == Some('?')
            && matches!(
                parser.scanner.remains().chars().nth(1),
                None | Some(' ')
                    | Some('\t')
                    | Some('\n')
                    | Some('\r')
                    | Some('#')
            );
        if explicit {
            let start_pos = parser.scanner.next_pos;
            parser.scanner.next_char();
            parser.push_event(YamlEvent::MapStart(
                None,
                None,
                YamlCollectionStyle::Flow,
                start_pos,
            ));
            parser.scanner.skip_flow_separation();
            self.stage = FlowSequenceStage::AwaitExplicitKey;
            return Ok(FrameAction::NeedChild(NodeArgs {
                first_indent_count: 0,
                rest_indent_count: 0,
                anchor: None,
                tag: None,
                mode: NodeMode::Flow,
                scalar_start: None,
                scalar_end: None,
            }));
        }
        if parser.scanner.peek_char() == Some(':')
            && matches!(
                parser.scanner.remains().chars().nth(1),
                None | Some(' ')
                    | Some('\t')
                    | Some('\n')
                    | Some('\r')
                    | Some('#')
            )
        {
            let start_pos = parser.scanner.next_pos;
            parser.push_event(YamlEvent::MapStart(
                None,
                None,
                YamlCollectionStyle::Flow,
                start_pos,
            ));
            parser.push_event(YamlEvent::Scalar(
                None,
                None,
                String::new(),
                YamlScalarStyle::Plain,
                start_pos,
                start_pos,
            ));
            parser.scanner.next_char();
            self.stage = FlowSequenceStage::NeedValue;
            return Ok(FrameAction::Continue);
        }
        parser.begin_event_capture();
        self.stage = FlowSequenceStage::AwaitImplicitKey {
            start_line: parser.scanner.next_pos.line,
            start_remaining_chars: parser.scanner.remains().chars().count(),
        };
        Ok(FrameAction::NeedChild(NodeArgs {
            first_indent_count: 0,
            rest_indent_count: 0,
            anchor: None,
            tag: None,
            mode: NodeMode::Flow,
            scalar_start: None,
            scalar_end: None,
        }))
    }
}

#[derive(Debug)]
struct FlowMapFrame {
    anchor: Option<String>,
    tag: Option<String>,
    started: bool,
    flow_start_line: usize,
    stage: FlowMapStage,
}

#[derive(Debug)]
enum FlowMapStage {
    NeedKey,
    AwaitKey {
        implicit: bool,
        start_remaining_chars: usize,
    },
    NeedValue,
    AwaitValue,
    AfterEntry,
}

impl FlowMapFrame {
    fn new(anchor: Option<String>, tag: Option<String>) -> Self {
        Self {
            anchor,
            tag,
            started: false,
            flow_start_line: 0,
            stage: FlowMapStage::NeedKey,
        }
    }

    fn step(
        &mut self,
        parser: &mut YamlParser<'_>,
    ) -> Result<FrameAction, Error> {
        if !self.started {
            let start_pos = parser.scanner.next_pos;
            parser.scanner.next_char();
            parser.push_event(YamlEvent::MapStart(
                self.anchor.take(),
                self.tag.take(),
                YamlCollectionStyle::Flow,
                start_pos,
            ));
            parser.push_state(YamlState::InFlowMapKey);
            self.flow_start_line = parser.scanner.done_pos.line;
            parser.scanner.skip_flow_separation();
            self.started = true;
            return Ok(FrameAction::Continue);
        }

        match self.stage {
            FlowMapStage::AwaitKey {
                implicit,
                start_remaining_chars,
            } => {
                parser.scanner.skip_flow_separation();
                if parser.scanner.peek_char() == Some(':') {
                    if implicit {
                        parser.check_implicit_key_length(
                            start_remaining_chars.saturating_sub(
                                parser.scanner.remains().chars().count(),
                            ),
                        )?;
                    }
                    parser.scanner.next_char();
                    self.stage = FlowMapStage::NeedValue;
                } else {
                    let pos = parser.scanner.next_pos;
                    parser.push_event(YamlEvent::Scalar(
                        None,
                        None,
                        String::new(),
                        YamlScalarStyle::Plain,
                        pos,
                        pos,
                    ));
                    self.stage = FlowMapStage::AfterEntry;
                }
                return Ok(FrameAction::Continue);
            }
            FlowMapStage::AwaitValue => {
                self.stage = FlowMapStage::AfterEntry;
                return Ok(FrameAction::Continue);
            }
            FlowMapStage::NeedValue => {
                parser.scanner.skip_flow_separation();
                if matches!(
                    parser.scanner.peek_char(),
                    Some(',') | Some('}') | Some(']') | None
                ) {
                    let pos = parser.scanner.next_pos;
                    parser.push_event(YamlEvent::Scalar(
                        None,
                        None,
                        String::new(),
                        YamlScalarStyle::Plain,
                        pos,
                        pos,
                    ));
                    self.stage = FlowMapStage::AfterEntry;
                    return Ok(FrameAction::Continue);
                }
                self.stage = FlowMapStage::AwaitValue;
                return Ok(FrameAction::NeedChild(NodeArgs {
                    first_indent_count: 0,
                    rest_indent_count: 0,
                    anchor: None,
                    tag: None,
                    mode: NodeMode::Flow,
                    scalar_start: None,
                    scalar_end: None,
                }));
            }
            FlowMapStage::AfterEntry => {
                parser.scanner.skip_flow_separation();
                match parser.scanner.peek_char() {
                    Some(',') => {
                        parser.scanner.next_char();
                        if parser.scanner.peek_char() == Some('#') {
                            return Err(Error::new(
                                ErrorKind::AmbiguityPlainScalar,
                                "Comment must be preceded by a space after \
                                 ',' in a flow mapping"
                                    .to_string(),
                                parser.scanner.next_pos,
                                parser.scanner.next_pos,
                            ));
                        }
                        parser.scanner.skip_flow_separation();
                        if parser.scanner.peek_char() == Some('}') {
                            parser.scanner.next_char();
                            parser.push_event(YamlEvent::MapEnd(
                                parser.scanner.done_pos,
                            ));
                            parser.pop_state();
                            return Ok(FrameAction::Done);
                        }
                        if parser.scanner.peek_char() == Some(',') {
                            return Err(Error::new(
                                ErrorKind::UnfinishedMapIndicator,
                                format!(
                                    "Expecting a key after ',' in flow \
                                     mapping, but got: {:?}",
                                    parser.scanner.remains()
                                ),
                                parser.scanner.next_pos,
                                parser.scanner.next_pos,
                            ));
                        }
                        self.stage = FlowMapStage::NeedKey;
                        return Ok(FrameAction::Continue);
                    }
                    Some('}') => {
                        parser.scanner.next_char();
                        parser.push_event(YamlEvent::MapEnd(
                            parser.scanner.done_pos,
                        ));
                        parser.pop_state();
                        return Ok(FrameAction::Done);
                    }
                    Some(c) => {
                        return Err(Error::new(
                            ErrorKind::UnfinishedMapIndicator,
                            format!(
                                "Expecting ',' or '}}' in flow mapping, but \
                                 got '{c}'"
                            ),
                            parser.scanner.next_pos,
                            parser.scanner.next_pos,
                        ));
                    }
                    None => {
                        return Err(Error::new(
                            ErrorKind::UnfinishedMapIndicator,
                            "Unfinished flow mapping".to_string(),
                            parser.scanner.next_pos,
                            parser.scanner.next_pos,
                        ));
                    }
                }
            }
            FlowMapStage::NeedKey => {}
        }

        parser.scanner.skip_flow_separation();
        if parser.scanner.peek_char() == Some('}') {
            parser.scanner.next_char();
            parser.push_event(YamlEvent::MapEnd(parser.scanner.done_pos));
            parser.pop_state();
            return Ok(FrameAction::Done);
        }
        parser.check_flow_entry_indentation(self.flow_start_line)?;
        parser.check_flow_line_start()?;
        let start_remaining_chars = parser.scanner.remains().chars().count();
        if parser.scanner.peek_char() == Some(':') {
            let pos = parser.scanner.next_pos;
            parser.push_event(YamlEvent::Scalar(
                None,
                None,
                String::new(),
                YamlScalarStyle::Plain,
                pos,
                pos,
            ));
            parser.scanner.next_char();
            self.stage = FlowMapStage::NeedValue;
            return Ok(FrameAction::Continue);
        }
        let explicit = parser.scanner.peek_char() == Some('?')
            && matches!(
                parser.scanner.remains().chars().nth(1),
                None | Some(' ')
                    | Some('\t')
                    | Some('\n')
                    | Some('\r')
                    | Some('#')
            );
        if explicit {
            parser.scanner.next_char();
            parser.scanner.skip_flow_separation();
        }
        if parser.scanner.peek_char() == Some(',') {
            return Err(Error::new(
                ErrorKind::UnfinishedMapIndicator,
                "A flow mapping entry may not start with ','".to_string(),
                parser.scanner.next_pos,
                parser.scanner.next_pos,
            ));
        }
        self.stage = FlowMapStage::AwaitKey {
            implicit: !explicit,
            start_remaining_chars,
        };
        Ok(FrameAction::NeedChild(NodeArgs {
            first_indent_count: 0,
            rest_indent_count: 0,
            anchor: None,
            tag: None,
            mode: NodeMode::Flow,
            scalar_start: None,
            scalar_end: None,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::MAX_NESTING_DEPTH;

    fn streaming_events(input: &str) -> Result<Vec<YamlEvent>, Error> {
        let mut parser = StreamingParser::new(input, MAX_NESTING_DEPTH)?;
        let mut events = Vec::new();
        while let Some(event) = parser.next_event()? {
            events.push(event);
        }
        Ok(events)
    }

    fn assert_event_parity(input: &str) {
        let expected = YamlParser::parse_to_events_with_max_depth(
            input,
            MAX_NESTING_DEPTH,
        )
        .unwrap();
        let actual = streaming_events(input).unwrap();
        assert_eq!(actual, expected, "{input:?}");
    }

    #[test]
    fn scalar_document_matches_batch_parser() {
        assert_event_parity("hello\n");
        assert_event_parity("\"hello\"\n");
    }

    #[test]
    fn block_sequence_matches_batch_parser() {
        assert_event_parity("- one\n- two\n- three\n");
        assert_event_parity("---\n- one\n- two\n...\n");
        assert_event_parity("- - one\n  - two\n- three\n");
    }

    #[test]
    fn batch_parser_parity_for_compact_nodes() {
        assert_event_parity("a: 1\nb: [two, three]\n");
        assert_event_parity("{a: 1, b: [2, 3]}\n");
        assert_event_parity("- key: value\n  other: 2\n");
        assert_event_parity("- [one, two]\n- {three: 3}\n");
    }

    #[test]
    fn block_map_matches_batch_parser() {
        assert_event_parity("a: 1\nb: two\n");
        assert_event_parity("outer:\n  inner: value\n  other: 2\n");
        assert_event_parity("items:\n- one\n- two\n");
        assert_event_parity("map:\n  nested:\n    value: 3\n");
        assert_event_parity("\"quoted\": 1\nnext: 2\n");
        assert_event_parity("a: 1\n? [complex, key]\n: value\n");
        assert_event_parity("&a a: &b b\n*b : *a\n");
        assert_event_parity("-\n  &a : a\n  b: &b\n");
        assert_event_parity("top3:\n  &k3 key3: three\n");
        assert_event_parity("!!str &a1 \"foo\":\n  !!str bar\n&a2 baz : *a1\n");
        assert_event_parity("? ? \n  : x\n:\n");
    }

    #[test]
    fn flow_collections_match_batch_parser() {
        assert_event_parity("[one, two, three]\n");
        assert_event_parity("{a: 1, b: [two, three]}\n");
        assert_event_parity("[{a: 1}, [2, 3]]\n");
        assert_event_parity("[a: 1, b: 2]\n");
    }

    #[test]
    fn multi_document_stream_matches_batch_parser() {
        assert_event_parity("---\n- one\n---\n- two\n");
    }

    #[test]
    fn starts_yielding_before_full_sequence_is_parsed() {
        let input = "- one\n- two\n- three\n";
        let mut parser =
            StreamingParser::new(input, MAX_NESTING_DEPTH).unwrap();
        assert_eq!(parser.next_event().unwrap(), Some(YamlEvent::StreamStart));
        assert_eq!(
            parser.next_event().unwrap(),
            Some(YamlEvent::DocumentStart(
                false,
                crate::YamlPosition::new(1, 1)
            ))
        );
        assert!(matches!(
            parser.next_event().unwrap(),
            Some(YamlEvent::SequenceStart(..))
        ));
        assert!(matches!(
            parser.next_event().unwrap(),
            Some(YamlEvent::Scalar(_, _, ref value, ..)) if value == "one"
        ));
        assert!(parser.parser.scanner.offset() < input.len());
    }

    #[test]
    fn starts_yielding_before_full_map_is_parsed() {
        let input = "one: 1\ntwo: 2\nthree: 3\n";
        let mut parser =
            StreamingParser::new(input, MAX_NESTING_DEPTH).unwrap();
        assert_eq!(parser.next_event().unwrap(), Some(YamlEvent::StreamStart));
        assert!(matches!(
            parser.next_event().unwrap(),
            Some(YamlEvent::DocumentStart(..))
        ));
        assert!(matches!(
            parser.next_event().unwrap(),
            Some(YamlEvent::MapStart(..))
        ));
        assert!(matches!(
            parser.next_event().unwrap(),
            Some(YamlEvent::Scalar(_, _, ref value, ..)) if value == "one"
        ));
        assert!(parser.parser.scanner.offset() < input.len());
    }

    #[test]
    fn starts_yielding_before_full_flow_sequence_is_parsed() {
        let input = "[one, two, three, four]\n";
        let mut parser =
            StreamingParser::new(input, MAX_NESTING_DEPTH).unwrap();
        assert_eq!(parser.next_event().unwrap(), Some(YamlEvent::StreamStart));
        assert!(matches!(
            parser.next_event().unwrap(),
            Some(YamlEvent::DocumentStart(..))
        ));
        assert!(matches!(
            parser.next_event().unwrap(),
            Some(YamlEvent::SequenceStart(..))
        ));
        assert!(matches!(
            parser.next_event().unwrap(),
            Some(YamlEvent::Scalar(_, _, ref value, ..)) if value == "one"
        ));
        assert!(parser.parser.scanner.offset() < input.len());
    }

    #[test]
    fn starts_yielding_before_property_decorated_node_is_parsed() {
        let input = "&anchor [one, two, three, four]\n";
        let mut parser =
            StreamingParser::new(input, MAX_NESTING_DEPTH).unwrap();
        assert_eq!(parser.next_event().unwrap(), Some(YamlEvent::StreamStart));
        assert!(matches!(
            parser.next_event().unwrap(),
            Some(YamlEvent::DocumentStart(..))
        ));
        assert!(matches!(
            parser.next_event().unwrap(),
            Some(YamlEvent::SequenceStart(..))
        ));
        assert!(parser.parser.scanner.offset() < input.len());
    }

    #[test]
    fn starts_yielding_before_complex_block_map_key_is_parsed() {
        let input = "[one, two]: value\n";
        let mut parser =
            StreamingParser::new(input, MAX_NESTING_DEPTH).unwrap();
        assert_eq!(parser.next_event().unwrap(), Some(YamlEvent::StreamStart));
        assert!(matches!(
            parser.next_event().unwrap(),
            Some(YamlEvent::DocumentStart(..))
        ));
        assert!(matches!(
            parser.next_event().unwrap(),
            Some(YamlEvent::MapStart(..))
        ));
        assert!(parser.parser.scanner.offset() < input.len());
    }

    #[test]
    fn starts_yielding_before_nested_flow_map_is_parsed() {
        let input = "[{a: 1}, {b: 2}]\n";
        let mut parser =
            StreamingParser::new(input, MAX_NESTING_DEPTH).unwrap();
        assert_eq!(parser.next_event().unwrap(), Some(YamlEvent::StreamStart));
        assert!(matches!(
            parser.next_event().unwrap(),
            Some(YamlEvent::DocumentStart(..))
        ));
        assert!(matches!(
            parser.next_event().unwrap(),
            Some(YamlEvent::SequenceStart(..))
        ));
        assert!(matches!(
            parser.next_event().unwrap(),
            Some(YamlEvent::MapStart(..))
        ));
        assert!(parser.parser.scanner.offset() < input.len());
    }

    #[test]
    fn later_document_invalid_character_does_not_poison_first_document() {
        let input = "---\nok: true\n---\nbad: \0\n";
        let mut parser =
            StreamingParser::new(input, MAX_NESTING_DEPTH).unwrap();
        loop {
            match parser.next_event() {
                Ok(Some(YamlEvent::DocumentEnd(..))) => break,
                Ok(Some(_)) => {}
                result => {
                    panic!("unexpected first-document result: {result:?}")
                }
            }
        }
        let error = loop {
            match parser.next_event() {
                Ok(Some(_)) => {}
                Ok(None) => panic!("invalid second document reached EOF"),
                Err(error) => break error,
            }
        };
        assert_eq!(error.kind(), ErrorKind::InvalidCharacter);
    }

    #[test]
    fn deeply_nested_collections_fail_without_overflowing_the_stack() {
        let flow = format!("{}1{}", "[".repeat(5_000), "]".repeat(5_000));
        let error = streaming_events(&flow).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::RecursionLimitExceeded);

        let block = format!("{}value", "- ".repeat(5_000));
        let error = streaming_events(&block).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::RecursionLimitExceeded);
    }

    #[test]
    fn event_parity_over_yaml_test_suite() {
        fn yaml_inputs(
            dir: &std::path::Path,
            paths: &mut Vec<std::path::PathBuf>,
        ) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    yaml_inputs(&path, paths);
                } else if path.file_name().is_some_and(|name| name == "in.yaml")
                {
                    paths.push(path);
                }
            }
        }

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("yaml-test-suit-data/name");
        let mut paths = Vec::new();
        yaml_inputs(&root, &mut paths);
        paths.sort();
        assert!(!paths.is_empty());

        for path in paths {
            let input = std::fs::read_to_string(&path).unwrap();
            let expected = YamlParser::parse_to_events_with_max_depth(
                &input,
                MAX_NESTING_DEPTH,
            );
            let actual = streaming_events(&input);
            match (expected, actual) {
                (Ok(expected), Ok(actual)) => {
                    assert_eq!(actual, expected, "{}", path.display())
                }
                (Err(expected), Err(actual)) => {
                    assert_eq!(
                        actual.kind(),
                        expected.kind(),
                        "{}: batch={expected:?} streaming={actual:?}",
                        path.display(),
                    )
                }
                (expected, actual) => panic!(
                    "{}: batch={expected:?} streaming={actual:?}",
                    path.display()
                ),
            }
        }
    }
}
