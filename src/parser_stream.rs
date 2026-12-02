// SPDX-License-Identifier: Apache-2.0

use std::collections::VecDeque;

use crate::{
    Error, ErrorKind, YamlCollectionStyle, YamlEvent, YamlParser,
    YamlScalarStyle, YamlState,
    parser::{
        BlockMapTrigger, NodeStart, is_document_end_marker,
        is_document_start_marker, tab_content_is_block_node,
    },
};

/// A pull parser that keeps only the active collections and the
/// current node's events in memory.
///
/// Block sequences are fully resumable. Other node kinds are emitted
/// through the existing recursive node parser as a migration fallback;
/// this keeps the event sequence identical while collection frames are
/// introduced incrementally.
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
        let input = YamlParser::strip_bom(input);
        let parser = YamlParser::new_streaming(input, max_depth);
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
            validation_start_line: 1,
            document_start_offset: 0,
            document_start_line: 1,
        })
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
                if !self.start_node(0, 0, None, None)? {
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
                    )?;
                }
                FrameAction::Done => {
                    if frame.is_flow()
                        && !self.frames.last().is_some_and(Frame::is_flow)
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

    fn start_node(
        &mut self,
        first_indent_count: usize,
        rest_indent_count: usize,
        anchor: Option<String>,
        tag: Option<String>,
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

        match self
            .parser
            .classify_node_start(first_indent_count, rest_indent_count)?
        {
            NodeStart::BlockSequence { indent_count } => {
                self.frames.push(Frame::BlockSequence(
                    BlockSequenceFrame::new(indent_count, anchor, tag),
                ));
                Ok(true)
            }
            NodeStart::BlockMap {
                first_indent_count,
                rest_indent_count,
                trigger:
                    trigger @ (BlockMapTrigger::Separator
                    | BlockMapTrigger::TrailingColon),
            } if self.can_stream_block_map()? => {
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
                )? {
                    self.parser.push_event(event);
                }
                self.parser.expect_flow_end_separation()?;
                Ok(false)
            }
            NodeStart::PlainScalar => {
                if let Some(event) = self.parser.parse_scalar_event(
                    first_indent_count,
                    rest_indent_count,
                    anchor,
                    tag,
                )? {
                    self.parser.push_event(event);
                }
                Ok(false)
            }
            NodeStart::TabsConsumed => self.start_node(0, 0, anchor, tag),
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
            NodeStart::Alias
            | NodeStart::BlockMap { .. }
            | NodeStart::Properties => {
                self.parser.handle_node(
                    first_indent_count,
                    rest_indent_count,
                    anchor,
                    tag,
                )?;
                Ok(false)
            }
        }
    }

    fn drain_parser_events(&mut self) {
        let events = self.parser.take_all_events();
        self.pending.extend(events);
    }

    fn advance_flow_indentation(parser: &mut YamlParser<'_>) {
        let leading_spaces = parser
            .scanner
            .peek_line()
            .map(|line| line.chars().take_while(|c| *c == ' ').count())
            .unwrap_or(0);
        parser.scanner.advance(leading_spaces);
    }

    /// Conservatively select the streamed block-map frame only when
    /// every key at the mapping's indentation has the implicit
    /// plain-scalar form supported by the current frame. Complex keys
    /// continue through the recursive oracle until their dedicated
    /// key frames are implemented.
    fn can_stream_block_map(&self) -> Result<bool, Error> {
        let Some(first_line) = self.parser.scanner.peek_line() else {
            return Ok(false);
        };
        let key_indent = first_line.chars().take_while(|c| *c == ' ').count();
        for line in self.parser.scanner.remains().lines() {
            let trimmed = line.trim_start_matches(' ');
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let indent = line.chars().take_while(|c| *c == ' ').count();
            if indent < key_indent
                || is_document_start_marker(line)
                || is_document_end_marker(line)
            {
                break;
            }
            if indent != key_indent {
                continue;
            }
            let code = crate::parser::strip_inline_comment(trimmed);
            if code.starts_with([
                '?', ':', '\'', '"', '[', '{', '*', '&', '!', '-',
            ]) {
                return Ok(false);
            }
            if let Some(separator) =
                crate::parser::find_key_value_separator(code)
            {
                let value = code[separator + 1..].trim_start();
                if value.starts_with(['&', '!']) {
                    return Ok(false);
                }
                continue;
            }
            if code.ends_with(':') {
                continue;
            }
            return Ok(false);
        }
        Ok(true)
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

#[derive(Debug)]
struct NodeArgs {
    first_indent_count: usize,
    rest_indent_count: usize,
    anchor: Option<String>,
    tag: Option<String>,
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
    Key,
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
    trigger: BlockMapTrigger,
    started: bool,
}

impl BlockMapFrame {
    fn new(
        first_indent_count: usize,
        rest_indent_count: usize,
        anchor: Option<String>,
        tag: Option<String>,
        trigger: BlockMapTrigger,
    ) -> Self {
        Self {
            stage: BlockMapStage::Key,
            first_indent_count,
            rest_indent_count,
            saved_block_indent: None,
            saved_map_key_indent: None,
            value_first_indent_count: first_indent_count,
            value_rest_indent_count: first_indent_count,
            is_first_line: true,
            anchor,
            tag,
            trigger,
            started: false,
        }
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
                parser.scanner.next_pos,
            ));
            parser.push_state(YamlState::InBlockMapKey);
            self.started = true;
            return Ok(FrameAction::Continue);
        }

        if self.stage == BlockMapStage::AwaitValue {
            parser.pop_state();
            parser.push_state(YamlState::InBlockMapKey);
            self.stage = BlockMapStage::Key;
            return Ok(FrameAction::Continue);
        }

        let Some(line) = parser.scanner.peek_line() else {
            return self.finish(parser);
        };
        if line.chars().all(|c| matches!(c, ' ' | '\t' | '\r' | '\n')) {
            parser.scanner.next_line();
            return Ok(FrameAction::Continue);
        }
        let cur_indent = line.chars().take_while(|c| *c == ' ').count();
        let desired_indent_count = if self.is_first_line {
            self.is_first_line = false;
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
            parser.map_key_indent = Some(
                if parser.scanner.done_pos.line == parser.scanner.next_pos.line
                {
                    parser.scanner.next_pos.column.saturating_sub(1)
                } else {
                    cur_indent
                },
            );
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

        // The frame currently handles implicit plain-scalar keys. More
        // complex keys remain on the recursive fallback path before the
        // map frame is selected.
        if self.trigger != BlockMapTrigger::Separator
            && self.trigger != BlockMapTrigger::TrailingColon
        {
            return Err(Error::new(
                ErrorKind::Bug,
                "unsupported streaming block-map key trigger".to_string(),
                parser.scanner.next_pos,
                parser.scanner.next_pos,
            ));
        }
        if trimmed_line.starts_with('?')
            || trimmed_line.starts_with(':')
            || trimmed_line.starts_with('&')
            || trimmed_line.starts_with('*')
            || trimmed_line.starts_with('!')
            || trimmed_line.starts_with('[')
            || trimmed_line.starts_with('{')
            || trimmed_line.starts_with('\'')
            || trimmed_line.starts_with('"')
        {
            return Err(Error::new(
                ErrorKind::Bug,
                "complex block-map key reached the streaming frame".to_string(),
                parser.scanner.next_pos,
                parser.scanner.next_pos,
            ));
        }

        parser.begin_event_capture();
        let parse_result = parser.handle_plain_scalar(
            desired_indent_count,
            desired_indent_count,
            None,
            None,
        );
        let key_events = parser.end_event_capture();
        parse_result?;
        parser.emit_events(key_events);
        self.trigger = if parser.scanner.peek_char() == Some(':') {
            BlockMapTrigger::Separator
        } else {
            BlockMapTrigger::TrailingColon
        };
        parser.pop_state();
        parser.push_state(YamlState::InBlockMapValue);

        let value = self.parse_value_prefix(parser, desired_indent_count)?;
        match value {
            Some(args) => {
                self.stage = BlockMapStage::AwaitValue;
                Ok(FrameAction::NeedChild(args))
            }
            None => {
                parser.pop_state();
                parser.push_state(YamlState::InBlockMapKey);
                Ok(FrameAction::Continue)
            }
        }
    }

    fn parse_value_prefix(
        &mut self,
        parser: &mut YamlParser<'_>,
        key_indent: usize,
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
        let at_line_end = matches!(
            parser.scanner.peek_char(),
            None | Some('\n') | Some('\r')
        );
        if at_line_end {
            parser.scanner.next_char();
            parser.skip_comment_and_empty_lines();
            let Some(next_line) = parser.scanner.peek_line() else {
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
            }));
        }

        self.value_first_indent_count = 0;
        self.value_rest_indent_count = self.rest_indent_count + 1;
        let value_start = parser.classify_node_start(
            self.value_first_indent_count,
            self.value_rest_indent_count,
        )?;
        if matches!(value_start, NodeStart::BlockMap { .. }) {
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
        if matches!(value_start, NodeStart::BlockSequence { .. }) {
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
}

impl FlowSequenceFrame {
    fn new(anchor: Option<String>, tag: Option<String>) -> Self {
        Self {
            anchor,
            tag,
            started: false,
            flow_start_line: 0,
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
        parse_flow_sequence_entry(parser)?;
        parser.scanner.skip_flow_separation();
        match parser.scanner.peek_char() {
            Some(',') => {
                parser.scanner.next_char();
                if parser.scanner.peek_char() == Some('#') {
                    return Err(Error::new(
                        ErrorKind::AmbiguityPlainScalar,
                        "Comment must be preceded by a space after ',' in a \
                         flow sequence"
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
                            "Expecting an entry after ',' in flow sequence, \
                             but got: {:?}",
                            parser.scanner.remains()
                        ),
                        parser.scanner.next_pos,
                        parser.scanner.next_pos,
                    ));
                }
                Ok(FrameAction::Continue)
            }
            Some(']') => {
                parser.scanner.next_char();
                parser.push_event(YamlEvent::SequenceEnd(
                    parser.scanner.done_pos,
                ));
                parser.pop_state();
                Ok(FrameAction::Done)
            }
            Some(c) => Err(Error::new(
                ErrorKind::UnfinishedSequenceIndicator,
                format!("Expecting ',' or ']' in flow sequence, but got '{c}'"),
                parser.scanner.next_pos,
                parser.scanner.next_pos,
            )),
            None => Err(Error::new(
                ErrorKind::UnfinishedSequenceIndicator,
                "Unfinished flow sequence".to_string(),
                parser.scanner.next_pos,
                parser.scanner.next_pos,
            )),
        }
    }
}

fn parse_flow_sequence_entry(parser: &mut YamlParser<'_>) -> Result<(), Error> {
    parser.scanner.skip_flow_separation();
    if parser.scanner.peek_char() == Some('?')
        && matches!(
            parser.scanner.remains().chars().nth(1),
            None | Some(' ') | Some('\t') | Some('\n') | Some('\r') | Some('#')
        )
    {
        let start_pos = parser.scanner.next_pos;
        parser.scanner.next_char();
        parser.push_event(YamlEvent::MapStart(
            None,
            None,
            YamlCollectionStyle::Flow,
            start_pos,
        ));
        parser.scanner.skip_flow_separation();
        parser.handle_flow_node()?;
        parser.scanner.skip_flow_separation();
        if parser.scanner.peek_char() == Some(':') {
            parser.scanner.next_char();
            parser.scanner.skip_flow_separation();
            parser.handle_flow_node()?;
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
        }
        parser.push_event(YamlEvent::MapEnd(parser.scanner.done_pos));
        return Ok(());
    }

    if parser.scanner.peek_char() == Some(':')
        && matches!(
            parser.scanner.remains().chars().nth(1),
            None | Some(' ') | Some('\t') | Some('\n') | Some('\r') | Some('#')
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
        parser.handle_flow_node()?;
        parser.push_event(YamlEvent::MapEnd(parser.scanner.done_pos));
        return Ok(());
    }

    parser.begin_event_capture();
    let key_start_line = parser.scanner.next_pos.line;
    let key_start_remains = parser.scanner.remains();
    parser.handle_flow_node()?;
    parser.scanner.skip_flow_separation();
    if parser.scanner.peek_char() == Some(':') {
        if parser.scanner.next_pos.line != key_start_line {
            parser.end_event_capture();
            return Err(Error::new(
                ErrorKind::InvalidImplicitKey,
                "Implicit mapping key must be contained in a single line"
                    .to_string(),
                parser.scanner.next_pos,
                parser.scanner.next_pos,
            ));
        }
        parser.check_implicit_key_length(
            parser.consumed_chars_since(key_start_remains),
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
        parser.handle_flow_node()?;
        parser.push_event(YamlEvent::MapEnd(parser.scanner.done_pos));
    } else {
        let key_events = parser.end_event_capture();
        parser.emit_events(key_events);
    }
    Ok(())
}

#[derive(Debug)]
struct FlowMapFrame {
    anchor: Option<String>,
    tag: Option<String>,
    started: bool,
    flow_start_line: usize,
}

impl FlowMapFrame {
    fn new(anchor: Option<String>, tag: Option<String>) -> Self {
        Self {
            anchor,
            tag,
            started: false,
            flow_start_line: 0,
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

        parser.scanner.skip_flow_separation();
        if parser.scanner.peek_char() == Some('}') {
            parser.scanner.next_char();
            parser.push_event(YamlEvent::MapEnd(parser.scanner.done_pos));
            parser.pop_state();
            return Ok(FrameAction::Done);
        }
        parser.check_flow_entry_indentation(self.flow_start_line)?;
        parser.check_flow_line_start()?;
        parse_flow_map_entry(parser)?;
        parser.scanner.skip_flow_separation();
        match parser.scanner.peek_char() {
            Some(',') => {
                parser.scanner.next_char();
                if parser.scanner.peek_char() == Some('#') {
                    return Err(Error::new(
                        ErrorKind::AmbiguityPlainScalar,
                        "Comment must be preceded by a space after ',' in a \
                         flow mapping"
                            .to_string(),
                        parser.scanner.next_pos,
                        parser.scanner.next_pos,
                    ));
                }
                parser.scanner.skip_flow_separation();
                if parser.scanner.peek_char() == Some('}') {
                    parser.scanner.next_char();
                    parser
                        .push_event(YamlEvent::MapEnd(parser.scanner.done_pos));
                    parser.pop_state();
                    return Ok(FrameAction::Done);
                }
                if parser.scanner.peek_char() == Some(',') {
                    return Err(Error::new(
                        ErrorKind::UnfinishedMapIndicator,
                        format!(
                            "Expecting a key after ',' in flow mapping, but \
                             got: {:?}",
                            parser.scanner.remains()
                        ),
                        parser.scanner.next_pos,
                        parser.scanner.next_pos,
                    ));
                }
                Ok(FrameAction::Continue)
            }
            Some('}') => {
                parser.scanner.next_char();
                parser.push_event(YamlEvent::MapEnd(parser.scanner.done_pos));
                parser.pop_state();
                Ok(FrameAction::Done)
            }
            Some(c) => Err(Error::new(
                ErrorKind::UnfinishedMapIndicator,
                format!("Expecting ',' or '}}' in flow mapping, but got '{c}'"),
                parser.scanner.next_pos,
                parser.scanner.next_pos,
            )),
            None => Err(Error::new(
                ErrorKind::UnfinishedMapIndicator,
                "Unfinished flow mapping".to_string(),
                parser.scanner.next_pos,
                parser.scanner.next_pos,
            )),
        }
    }
}

fn parse_flow_map_entry(parser: &mut YamlParser<'_>) -> Result<(), Error> {
    let key_start_remains = parser.scanner.remains();
    let mut implicit_key = true;
    match parser.scanner.peek_char() {
        Some(':') => {
            let pos = parser.scanner.next_pos;
            parser.push_event(YamlEvent::Scalar(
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
                parser.scanner.remains().chars().nth(1),
                None | Some(' ')
                    | Some('\t')
                    | Some('\n')
                    | Some('\r')
                    | Some('#')
            ) =>
        {
            implicit_key = false;
            parser.scanner.next_char();
            parser.scanner.skip_flow_separation();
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
            } else {
                parser.handle_flow_node()?;
            }
        }
        Some(',') => {
            return Err(Error::new(
                ErrorKind::UnfinishedMapIndicator,
                "A flow mapping entry may not start with ','".to_string(),
                parser.scanner.next_pos,
                parser.scanner.next_pos,
            ));
        }
        _ => parser.handle_flow_node()?,
    }
    parser.scanner.skip_flow_separation();
    if parser.scanner.peek_char() == Some(':') {
        if implicit_key {
            parser.check_implicit_key_length(
                parser.consumed_chars_since(key_start_remains),
            )?;
        }
        parser.scanner.next_char();
        parser.scanner.skip_flow_separation();
        parser.handle_flow_node()?;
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
    }
    Ok(())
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
    fn recursive_fallback_matches_batch_parser() {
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
                        "{}",
                        path.display()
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
