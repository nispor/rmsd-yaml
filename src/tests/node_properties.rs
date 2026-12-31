// SPDX-License-Identifier: Apache-2.0

use std::io::Cursor;

use crate::{ErrorKind, Value, YamlParser, from_reader, from_str};

/// Exact input bytes reported by the `from_str` fuzz target that used
/// to overflow the stack. The fuzz target passes this through
/// `String::from_utf8_lossy`, so the parser sees `U+FFFD` replacement
/// characters inside the anchor names and property tokens.
const FUZZ_STACK_OVERFLOW_INPUT: &[u8] = &[
    97, 48, 58, 32, 38, 97, 255, 255, 255, 255, 255, 255, 255, 50, 58, 32, 38,
    97, 50, 32, 91, 42, 42, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255,
    255, 255, 255, 50, 58, 32, 38, 97, 50, 32, 91, 42, 42, 255, 255, 255, 255,
    255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 8,
    255, 97, 49, 44, 42, 97, 49, 44, 42, 97, 49, 39, 59, 0, 42, 97, 49, 44, 42,
    97, 49, 44, 42, 97, 49, 44, 14, 14, 14, 14, 14, 14, 14, 14, 255, 255, 255,
    255, 255, 255, 255, 255, 42, 97, 49, 44, 42, 97, 49, 44, 42, 97, 255, 255,
    255, 255, 255, 8, 255, 97, 49, 44, 42, 97, 49, 44, 42, 97, 49, 39, 59, 0,
    42, 97, 49, 44, 42, 97, 49, 44, 42, 97, 49, 44, 14, 14, 14, 14, 14, 14, 14,
    14, 255, 255, 255, 255, 255, 255, 255, 255, 42, 97, 49, 44, 42, 97, 49, 44,
    42, 97, 49, 93, 10,
];

#[test]
fn fuzz_stack_overflow_input_is_rejected() {
    let input = String::from_utf8_lossy(FUZZ_STACK_OVERFLOW_INPUT);
    let err = from_str::<Value>(&input).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidAnchor);

    // Raw bytes through the reader are invalid UTF-8 and must be
    // rejected before parsing.
    let err = from_reader::<_, Value>(Cursor::new(FUZZ_STACK_OVERFLOW_INPUT))
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidUtf8);

    // The recursive batch parser must not overflow either; it may
    // report a different error kind for this malformed input.
    let _ = YamlParser::parse_to_events(&input);
}

#[test]
fn duplicate_same_line_node_properties_error_instead_of_overflowing_stack() {
    // Regression: when a same-line second anchor (or a pair of
    // properties before an implicit mapping key) followed an already
    // consumed property, `parse_block_node_prefix()` broke out without
    // consuming input. The streaming parser then retried the same node
    // in `start_node()` forever and overflowed the stack. Such a node
    // has duplicate properties and must be rejected cleanly.
    for input in [
        "&a &b key: value\n",
        "&a &b [x: y]\n",
        "&a4 !!map &a5 !!str key5: value4\n",
        "!!str &a !!str key: value\n",
    ] {
        let err = from_str::<Value>(input).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidAnchor, "{input:?}");
        let err =
            from_reader::<_, Value>(Cursor::new(input.as_bytes())).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidAnchor, "{input:?}");
        // The recursive batch parser must not overflow either; it may
        // report a different error kind for this malformed input.
        let _ = YamlParser::parse_to_events(input);
    }

    // Valid properties, including a key anchored on a following line,
    // must still parse.
    for input in [
        "&a !!str key: value\n",
        "!foo &b key: value\n",
        "&node\n&key key: value\n",
        "&a4 !!map\n&a5 !!str key5: value4\n",
        "top1: &node1\n  &k1 key1: val1\n",
    ] {
        assert!(from_str::<Value>(input).is_ok(), "{input:?}");
    }
}
