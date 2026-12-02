// SPDX-License-Identifier: Apache-2.0

use std::str::FromStr;

use pretty_assertions::assert_eq;
use serde::Deserialize;

use crate::{
    ErrorKind, Value, YamlCollectionStyle, YamlEvent, YamlParseOption,
    YamlParser, YamlPosition, YamlScalarStyle, from_reader_with_opt, from_str,
    from_str_with_opt,
};

#[test]
fn test_map_of_plain_scalar() {
    super::testlib::init_logger();
    assert_eq!(
        YamlParser::parse_to_events("a: 1\nb: 2\n").unwrap(),
        vec![
            YamlEvent::StreamStart,
            YamlEvent::DocumentStart(false, YamlPosition::new(1, 1)),
            YamlEvent::MapStart(
                None,
                None,
                YamlCollectionStyle::Block,
                YamlPosition::new(1, 1)
            ),
            YamlEvent::Scalar(
                None,
                None,
                "a".to_string(),
                YamlScalarStyle::Plain,
                YamlPosition::new(1, 1),
                YamlPosition::new(1, 1)
            ),
            YamlEvent::Scalar(
                None,
                None,
                "1".to_string(),
                YamlScalarStyle::Plain,
                YamlPosition::new(1, 4),
                YamlPosition::new(1, 4)
            ),
            YamlEvent::Scalar(
                None,
                None,
                "b".to_string(),
                YamlScalarStyle::Plain,
                YamlPosition::new(2, 1),
                YamlPosition::new(2, 1)
            ),
            YamlEvent::Scalar(
                None,
                None,
                "2".to_string(),
                YamlScalarStyle::Plain,
                YamlPosition::new(2, 4),
                YamlPosition::new(2, 4)
            ),
            YamlEvent::MapEnd(YamlPosition::new(2, 5)),
            YamlEvent::DocumentEnd(false, YamlPosition::new(2, 5)),
            YamlEvent::StreamEnd,
        ]
    )
}

#[test]
fn test_map_of_plain_scalar_in_two_lines() {
    assert_eq!(
        YamlParser::parse_to_events("a:\n  b\n").unwrap(),
        vec![
            YamlEvent::StreamStart,
            YamlEvent::DocumentStart(false, YamlPosition::new(1, 1)),
            YamlEvent::MapStart(
                None,
                None,
                YamlCollectionStyle::Block,
                YamlPosition::new(1, 1)
            ),
            YamlEvent::Scalar(
                None,
                None,
                "a".to_string(),
                YamlScalarStyle::Plain,
                YamlPosition::new(1, 1),
                YamlPosition::new(1, 1)
            ),
            YamlEvent::Scalar(
                None,
                None,
                "b".to_string(),
                YamlScalarStyle::Plain,
                YamlPosition::new(2, 3),
                YamlPosition::new(2, 3)
            ),
            YamlEvent::MapEnd(YamlPosition::new(2, 4)),
            YamlEvent::DocumentEnd(false, YamlPosition::new(2, 4)),
            YamlEvent::StreamEnd,
        ]
    )
}

#[test]
fn test_deserialize_bool() {
    assert_eq!(from_str::<bool>("true").unwrap(), true);
    assert_eq!(from_str::<bool>("false").unwrap(), false);
    assert_eq!(
        from_str::<bool>("yes").unwrap_err().kind(),
        ErrorKind::InvalidBool
    );
}

#[test]
fn test_all_yaml_core_bool_spellings() {
    // YAML 1.2 Core Schema (10.3.1) recognizes all six of
    // `true|True|TRUE` and `false|False|FALSE` as booleans. The old
    // `as_bool` only accepted lowercase, so e.g. `TRUE` failed to
    // deserialize into a `bool` field and also leaked into
    // `deserialize_any` as the plain string `"TRUE"`.
    for (w, expected) in [
        ("true", true),
        ("True", true),
        ("TRUE", true),
        ("false", false),
        ("False", false),
        ("FALSE", false),
    ] {
        assert_eq!(
            from_str::<bool>(w).unwrap(),
            expected,
            "{w:?} should deserialize to {expected}"
        );
        let got: Value = from_str(w).unwrap();
        assert_eq!(
            got.as_bool().unwrap(),
            expected,
            "{w:?} should be a bool in the generic Value path"
        );
    }
    // The YAML 1.1 words (`yes`/`no`/`on`/`off`) and single digits
    // must *not* be booleans under YAML 1.2; they stay ordinary
    // strings / integers.
    for w in ["yes", "no", "on", "off"] {
        assert!(from_str::<bool>(w).is_err(), "{w:?} is not a YAML 1.2 bool");
        let got: Value = from_str(w).unwrap();
        assert!(got.as_bool().is_err());
        assert_eq!(got.as_str().unwrap(), w, "{w:?} must stay a string");
    }
    // A quoted scalar is never a bool, even when its content is a
    // valid bool spelling (already covered by
    // `test_quoted_numeric_and_bool_like_scalars_are_not_coerced` but
    // restated here since the bool set just widened).
    assert!(from_str::<bool>("\"True\"").is_err());
}

#[test]
fn test_deserialize_char() {
    assert_eq!(from_str::<char>("a").unwrap(), 'a');
    assert_eq!(
        from_str::<char>("ab").unwrap_err().kind(),
        ErrorKind::UnexpectedYamlNodeType
    );
    // Null / integer / bool scalars must not be coerced to their
    // single-character text (`~` -> '~', `0` -> '0'). `as_char` must
    // respect the same null/number/bool gates as `as_str`, `as_bool`,
    // `as_f64`, keeping type-safety consistent.
    for c in ["~", "null", "Null", "NULL", "0", "1", "42", "true", "FALSE"] {
        assert!(
            from_str::<char>(c).is_err(),
            "{c:?} is not a valid YAML char"
        );
    }
    // A *quoted* single-character scalar is an ordinary string and does
    // resolve to a char (its content is not a number / bool / null).
    assert_eq!(from_str::<char>("\"0\"").unwrap(), '0');
    assert_eq!(from_str::<char>("\"~\"").unwrap(), '~');
    assert_eq!(from_str::<char>("'a'").unwrap(), 'a');
}

#[test]
fn test_deserialize_integers() {
    assert_eq!(from_str::<u64>("42").unwrap(), 42);
    assert_eq!(from_str::<u64>("0xfa").unwrap(), 0xfa);
    assert_eq!(from_str::<u64>("0o20").unwrap(), 16);
    assert_eq!(from_str::<u64>("0b10").unwrap(), 2);
    assert_eq!(from_str::<i64>("-42").unwrap(), -42);
    assert_eq!(from_str::<i64>("+42").unwrap(), 42);
    assert_eq!(
        from_str::<u8>("300").unwrap_err().kind(),
        ErrorKind::NumberOverflow
    );
    assert_eq!(
        from_str::<u64>("abc").unwrap_err().kind(),
        ErrorKind::InvalidNumber
    );
}

#[test]
fn test_i64_min_and_boundaries() {
    // `i64::MIN` has a magnitude (`2^63`) that does not fit in an `i64`,
    // so the old parse-by-unsigned-magnitude-then-negate logic rejected
    // it. Every base spelling of `i64::MIN` must deserialize to the
    // minimum value instead (matching `serde_yaml`, which parses the
    // whole signed token with `i64::from_str`).
    let mag: i128 = 1 << 63;
    assert_eq!(from_str::<i64>("-9223372036854775808").unwrap(), i64::MIN);
    assert_eq!(from_str::<i64>(&format!("-0x{:x}", mag)).unwrap(), i64::MIN);
    assert_eq!(from_str::<i64>(&format!("-0o{:o}", mag)).unwrap(), i64::MIN);
    assert_eq!(from_str::<i64>(&format!("-0b{:b}", mag)).unwrap(), i64::MIN);
    // `i64::MAX` still parses, and `one-past` either end is rejected as
    // out of range rather than silently wrapping.
    assert_eq!(from_str::<i64>("9223372036854775807").unwrap(), i64::MAX);
    assert!(from_str::<i64>("9223372036854775808").is_err());
    assert!(from_str::<i64>("-9223372036854775809").is_err());
    // A negative plain integer and the narrower signed targets still work.
    assert_eq!(from_str::<i64>("-42").unwrap(), -42);
    assert_eq!(from_str::<i32>("-2147483648").unwrap(), i32::MIN);
    // The generic `Value` path carries the integer too.
    let got: Value = from_str("-9223372036854775808").unwrap();
    assert_eq!(got.as_i64().unwrap(), i64::MIN);
}

#[test]
fn test_integer_parse_errors_are_radix_specific() {
    // Regression: the i128 rework of `as_i64` collapsed all radix
    // error messages into the generic decimal wording. Malformed
    // hex / octal / binary literals must say which radix is wrong at
    // the `Value` API level (the `from_str` deserializer path rewrites
    // the message into serde's "invalid type" form).
    for (bad, needle) in [
        ("0xzz", "hexadecimal"),
        ("0o9", "octal"),
        ("0b2", "binary"),
        ("12a", "signed integer"),
    ] {
        let err = crate::Value::from_str(bad).unwrap().as_i64().unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidNumber, "{bad:?} -> {err}");
        assert!(
            err.msg().contains(needle),
            "{bad:?} should mention {needle:?}, got: {err}"
        );
    }
    // A range overflow keeps the radix hint as well.
    let err = crate::Value::from_str("0xffffffffffffffff")
        .unwrap()
        .as_i64()
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidNumber, "got: {err}");
    assert!(err.msg().contains("hexadecimal"), "got: {err}");
}

#[test]
fn test_deserialize_floats() {
    assert_eq!(from_str::<f64>("1.5").unwrap(), 1.5);
    assert_eq!(from_str::<f64>("-2.25").unwrap(), -2.25);
    assert_eq!(from_str::<f64>("1e3").unwrap(), 1000.0);
    assert_eq!(from_str::<f64>(".inf").unwrap(), f64::INFINITY);
    assert_eq!(from_str::<f64>("-.inf").unwrap(), f64::NEG_INFINITY);
    assert!(from_str::<f64>(".nan").unwrap().is_nan());
    assert_eq!(from_str::<f32>("1.5").unwrap(), 1.5_f32);
}

#[test]
fn test_bare_inf_nan_infinity_are_strings_not_floats() {
    // Per the YAML 1.2 Core Schema (10.3), only the dot forms `.inf`,
    // `+.inf`, `-.inf` and `.nan` resolve to real numbers. The bare
    // words `inf`, `infinity` and `nan`, whatever their sign and/or
    // casing, are ordinary strings. The bug they used to trigger was a
    // straight copy-paste of Rust's `f64::FromStr` semantics (which
    // does accept `inf`/`nan`/`infinity` in any case), leaking into
    // both the generic `deserialize_any` path (they became `null` when
    // fed into a generic `Value` target) and the `as_f64` path (they
    // parsed to `-inf`/`inf`/`NaN`).
    //
    // Generic `Value` target: each bare word stays a string.
    for w in [
        "inf",
        "-inf",
        "+inf",
        "INF",
        "Inf",
        "infinity",
        "-infinity",
        "INFINITY",
        "Infinity",
        "nan",
        "NaN",
        "Nan",
        "-nan",
        "+nan",
    ] {
        let got: Value = from_str(w).unwrap();
        assert_eq!(
            got.as_str().unwrap(),
            w,
            "bare word {w:?} should deserialize to a string"
        );
        assert!(got.as_f64().is_err(), "{w:?} must not be a float");
    }
    // Generic / String target: identity round trip.
    for w in ["inf", "-inf", "infinity", "nan", "-nan"] {
        assert_eq!(from_str::<String>(w).unwrap(), w);
    }
    // Deserializing into a concrete numeric target is a type error,
    // matching serde_yaml ("invalid type: string `inf`, expected f64").
    assert!(from_str::<f64>("inf").is_err());
    assert!(from_str::<f64>("NaN").is_err());
    assert!(from_str::<f64>("-infinity").is_err());
    let err = from_str::<f64>("inf").unwrap_err();
    assert!(
        err.msg()
            .contains("invalid type: string \"inf\", expected f64"),
        "got: {err}"
    );
    // The dot forms and genuine YAML numeric floats must still be
    // floats, so the fix does not over-reject.
    assert_eq!(from_str::<f64>(".inf").unwrap(), f64::INFINITY);
    assert_eq!(from_str::<f64>("+.inf").unwrap(), f64::INFINITY);
    assert_eq!(from_str::<f64>("-.inf").unwrap(), f64::NEG_INFINITY);
    assert!(from_str::<f64>(".nan").unwrap().is_nan());
    assert_eq!(from_str::<f64>("1e400").unwrap(), f64::INFINITY);
    assert_eq!(from_str::<f64>("-1e400").unwrap(), f64::NEG_INFINITY);
    assert_eq!(from_str::<f64>("5.").unwrap(), 5.0);
    assert_eq!(from_str::<f64>(".5").unwrap(), 0.5);
    // And `Value`-level type predicates report "not a float" too.
    for w in ["inf", "nan", "infinity"] {
        let v = crate::Value::from_str(w).unwrap();
        assert!(!v.is_float(), "{w:?} is not a YAML float");
        assert!(v.as_f64().is_err());
        assert_eq!(v.as_str().unwrap(), w);
    }
}

#[test]
fn test_multi_sign_float_words_are_invalid_numbers() {
    // `is_rust_float_word` strips exactly one optional sign, so a
    // token with repeated signs (`--inf`, `+-nan`) is malformed
    // garbage: at the `Value` API it is an invalid number, not a
    // plausible float word of the wrong type.
    for bad in ["--inf", "+-inf", "--nan", "+-nan", "--infinity"] {
        let v = crate::Value::from_str(bad).unwrap();
        let err = v.as_f64().unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidNumber, "{bad:?} -> {err}");
    }
    // Single-sign bare words are still ordinary strings (YAML 1.2).
    for w in ["-inf", "+inf", "-nan", "+nan", "-infinity"] {
        let got: Value = from_str(w).unwrap();
        assert_eq!(got.as_str().unwrap(), w, "{w:?} should stay a string");
        assert!(got.as_f64().is_err(), "{w:?} must not be a float");
    }
}

#[test]
fn test_deserialize_string() {
    assert_eq!(from_str::<String>("hello").unwrap(), "hello");
    assert_eq!(from_str::<String>("").unwrap(), "");
}

#[test]
fn borrowed_plain_scalars_borrow_from_input() {
    let borrowed: &str = from_str("hello").unwrap();
    assert_eq!(borrowed, "hello");
    let quoted: &str = from_str("'hello'").unwrap();
    assert_eq!(quoted, "hello");

    let map: std::collections::BTreeMap<&str, &str> =
        from_str("name: value\n").unwrap();
    assert_eq!(map.get("name"), Some(&"value"));

    let crlf: std::collections::BTreeMap<&str, &str> =
        from_str("first: one\r\nsecond: two\r\n").unwrap();
    assert_eq!(crlf.get("second"), Some(&"two"));

    let aliased: std::collections::BTreeMap<&str, &str> =
        from_str("a: &value borrowed\nb: *value\n").unwrap();
    assert_eq!(aliased.get("b"), Some(&"borrowed"));
}

#[test]
fn test_deserialize_unit_and_option() {
    assert_eq!(from_str::<()>("").unwrap(), ());
    assert_eq!(from_str::<Option<u32>>("").unwrap(), None);
    assert_eq!(from_str::<Option<u32>>("42").unwrap(), Some(42));
}

#[test]
fn test_deserialize_bytes_unsupported() {
    #[derive(Debug)]
    struct BytesProbe;

    struct BytesProbeVisitor;

    impl<'de> serde::de::Visitor<'de> for BytesProbeVisitor {
        type Value = ();

        fn expecting(
            &self,
            formatter: &mut std::fmt::Formatter,
        ) -> std::fmt::Result {
            formatter.write_str("bytes")
        }
    }

    impl<'de> Deserialize<'de> for BytesProbe {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            deserializer.deserialize_bytes(BytesProbeVisitor)?;
            Ok(Self)
        }
    }

    assert_eq!(
        from_str::<BytesProbe>("abc").unwrap_err().kind(),
        ErrorKind::BytesUnsupported
    );
}

#[test]
fn test_deserialize_enum() {
    #[derive(Debug, PartialEq, Deserialize)]
    enum UnitEnum {
        Alpha,
        Beta,
    }

    #[derive(Debug, PartialEq, Deserialize)]
    enum NewTypeEnum {
        Number(u32),
    }

    assert_eq!(from_str::<UnitEnum>("!Alpha").unwrap(), UnitEnum::Alpha);
    assert_eq!(
        from_str::<NewTypeEnum>("!Number 5").unwrap(),
        NewTypeEnum::Number(5)
    );
}

#[test]
fn test_alias_resolution() {
    let value = Value::from_str("a: &x 1\nb: *x\n").unwrap();
    let mut map = match value.data {
        crate::ValueData::Map(m) => *m,
        d => panic!("Expecting a map, but got {d:?}"),
    };
    let mut got = Vec::new();
    while let Some((k, v)) = map.pop() {
        got.push((
            k.as_str().unwrap().to_string(),
            v.as_str().unwrap().to_string(),
        ));
    }
    got.sort();
    assert_eq!(
        got,
        vec![
            ("a".to_string(), "1".to_string()),
            ("b".to_string(), "1".to_string())
        ]
    );

    assert_eq!(
        Value::from_str("b: *nope").unwrap_err().kind(),
        ErrorKind::UnknownAlias
    );
}

#[test]
fn test_indented_block_map_key() {
    // A document whose root block mapping is indented must not keep the
    // leading whitespace in its keys.
    let value =
        Value::from_str("        interfaces:\n          - a\n").unwrap();
    let map = match value.data {
        crate::ValueData::Map(m) => *m,
        d => panic!("Expecting a map, but got {d:?}"),
    };
    assert_eq!(map.len(), 1);
    for (k, v) in map.iter() {
        assert_eq!(k.as_str().unwrap(), "interfaces");
        assert!(matches!(v.data, crate::ValueData::Array(_)));
    }
}

#[test]
fn test_seq_entry_map_keys_after_nested_seq_value() {
    // A block mapping used as a block sequence entry whose value is a
    // nested block sequence: the following keys of the entry map sit at
    // the key's own column, which is one deeper than the sequence
    // indentation (`- bridge:` starts the key at column 4 while the
    // sequence itself is at column 2). Sibling keys like `mac-address`
    // and `name` must not be confused with a continuation of the value
    // scalar, and must not keep leading whitespace.
    let value = Value::from_str(
        "interfaces:\n  - bridge:\n      port:\n        - name: eth0\n    \
         mac-address: 00:00:5E:00:00:01\n    name: br1\n",
    )
    .unwrap();
    let map = match value.data {
        crate::ValueData::Map(m) => *m,
        d => panic!("Expecting a map, but got {d:?}"),
    };
    let interfaces = map.get(&Value::from("interfaces")).unwrap();
    let seq = match &interfaces.data {
        crate::ValueData::Array(seq) => seq,
        d => panic!("Expecting an array, but got {d:?}"),
    };
    assert_eq!(seq.len(), 1);
    let entry = match &seq[0].data {
        crate::ValueData::Map(m) => m,
        d => panic!("Expecting a map, but got {d:?}"),
    };
    assert_eq!(entry.len(), 3);
    for key in ["bridge", "mac-address", "name"] {
        assert!(
            entry.contains_key(&Value::from(key)),
            "missing key {key:?}: {entry:?}"
        );
    }
    assert_eq!(
        entry.get(&Value::from("mac-address")).unwrap().as_str(),
        Ok("00:00:5E:00:00:01")
    );
}

#[derive(Deserialize, PartialEq, Debug)]
struct NullableScalar {
    #[serde(rename = "a")]
    a: Option<String>,
}

#[test]
fn test_quoted_null_like_scalars_are_not_null() {
    // serde_yaml treats only plain `null`, `Null`, `NULL`, `~` and an
    // empty value as null; quoted scalars such as `"null"`, `"~"` and
    // `""` are ordinary strings and must deserialize to Some(...).
    for (input, expected) in [
        ("a: null\n", None),
        ("a: NULL\n", None),
        ("a: Null\n", None),
        ("a: ~\n", None),
        ("a: \n", None),
        ("a: \"null\"\n", Some("null".to_string())),
        ("a: \"~\"\n", Some("~".to_string())),
        ("a: \"\"\n", Some(String::new())),
    ] {
        let got: NullableScalar = from_str(input).unwrap();
        assert_eq!(got.a, expected, "input: {input:?}");
    }
}

#[derive(Deserialize, Debug)]
#[allow(dead_code)]
struct CwndRoute {
    #[serde(rename = "cwnd")]
    cwnd: Option<u32>,
    config: Option<Vec<CwndRoute>>,
}

#[test]
fn test_invalid_type_error_matches_serde_yaml() {
    // serde_yaml reports a type mismatch as
    // `{path}: invalid type: {actual}, expected {expected}` so that
    // users can locate the offending field, e.g.
    // `cwnd: invalid type: integer `-20`, expected u32`.
    let err = from_str::<CwndRoute>("cwnd: -20\n").unwrap_err();
    assert!(err.kind() == ErrorKind::InvalidNumber);
    assert!(
        err.msg()
            .contains("cwnd: invalid type: integer `-20`, expected u32"),
        "got: {}",
        err
    );
    // The path accumulates through nested maps and sequences, e.g.
    // `config[0].cwnd`.
    let err = from_str::<CwndRoute>("config:\n  - cwnd: abc\n").unwrap_err();
    assert!(
        err.msg().contains("config[0].cwnd: invalid type"),
        "got: {}",
        err
    );
}

#[test]
fn test_deserialize_empty_value_as_empty_map_and_seq() {
    #[derive(Deserialize, Debug, PartialEq)]
    struct Inner {
        #[serde(default)]
        items: Vec<i32>,
    }
    #[derive(Deserialize, Debug, PartialEq)]
    struct S {
        a: Inner,
    }
    #[derive(Deserialize, Debug, PartialEq)]
    struct T {
        x: Vec<i32>,
    }
    // `a:` and `x:` with empty values deserialize into empty
    // collections, matching serde_yaml.
    let s: S = from_str("a:\nb: 1\n").unwrap();
    assert_eq!(
        s,
        S {
            a: Inner { items: vec![] }
        }
    );
    let t: T = from_str("x:\n").unwrap();
    assert_eq!(t, T { x: vec![] });
}

#[test]
fn test_deserialize_any_null_scalar_is_null() {
    // `deserialize_any` checked `is_bool`/`is_integer`/`is_float`
    // before falling back to a plain string, but never checked
    // `is_null`, so a null scalar used to deserialize into the empty
    // string `""` instead of `Value::Null`.
    let got: Value = from_str("a: null\nb: ~\nc:\n").unwrap();
    for key in ["a", "b", "c"] {
        assert!(
            got.get(key).unwrap().is_null(),
            "{key:?} should deserialize to null"
        );
    }
}

#[test]
fn test_deserialize_any_empty_document_is_null() {
    // An empty stream (or one holding only whitespace/comments) has no
    // document, which the composer represents as `ValueData::Null`.
    // `deserialize_any` used to reject that variant with an internal
    // `ErrorKind::Bug` error instead of deserializing it as null.
    for input in ["", "\n", "# comment only\n", "---\n"] {
        let got: Value = from_str(input).unwrap();
        assert!(got.is_null(), "{input:?} should deserialize to null");
    }
}

#[test]
fn test_deserialize_any_rejects_tags_for_generic_targets() {
    #[derive(Debug)]
    struct NoEnumProbe;

    impl<'de> serde::Deserialize<'de> for NoEnumProbe {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            struct NoEnumVisitor;
            impl serde::de::Visitor<'_> for NoEnumVisitor {
                type Value = NoEnumProbe;
                fn expecting(
                    &self,
                    formatter: &mut std::fmt::Formatter,
                ) -> std::fmt::Result {
                    formatter.write_str("a generic any-value probe")
                }
            }
            deserializer
                .deserialize_any(NoEnumVisitor)
                .map(|_| NoEnumProbe)
        }
    }

    // Like serde_yaml, tagged nodes are delivered through serde's enum
    // mechanism. Generic "any" visitors without `visit_enum` (such as
    // this probe) therefore reject tagged YAML instead of resolving
    // tags transparently.
    for input in ["a: !!str 23\n", "a: !!int \"23\"\n", "a: !circle 1\n"] {
        assert!(
            from_str::<NoEnumProbe>(input).is_err(),
            "tagged input should be rejected by a generic any target: \
             {input:?}"
        );
    }
}

#[test]
fn test_serde_value_roundtrip_preserves_semantics() {
    // `from_str::<Value>` goes through serde's `Deserialize` impl,
    // which used to rebuild a fresh value tree and therefore dropped
    // explicit tags. The serde path must preserve the data model:
    // quoted empty scalars stay strings (`a: ''` must not become
    // null) and explicit tags must not disappear. Exact scalar
    // style, anchor and alias reproduction is not promised.
    for input in ["a: ''\n", "a: \"\"\n", "a: \"null\"\n"] {
        let value: Value = from_str(input).unwrap();
        let dumped = value.to_string().unwrap();
        let back: Value = from_str(&dumped).unwrap();
        assert!(
            matches!(back.get("a").unwrap().data, crate::ValueData::String(_)),
            "string round trip of {input:?} produced {dumped:?}"
        );
    }
    for (input, expected_tag) in [
        ("{ foo : !!str }\n", "<tag:yaml.org,2002:str>"),
        ("- !!str y\n", "<tag:yaml.org,2002:str>"),
        ("!!map\n  a: 1\n", "<tag:yaml.org,2002:map>"),
    ] {
        let value: Value = from_str(input).unwrap();
        let dumped = value.to_string().unwrap();
        let back: Value = from_str(&dumped).unwrap();
        let tagged = match input {
            "{ foo : !!str }\n" => back.get("foo").unwrap(),
            "- !!str y\n" => &back.as_sequence().unwrap()[0],
            "!!map\n  a: 1\n" => &back,
            _ => unreachable!(),
        };
        assert!(
            matches!(&tagged.data, crate::ValueData::Tag(tag) if tag.name == expected_tag),
            "tag round trip of {input:?} produced {dumped:?}"
        );
    }
}

#[test]
fn test_type_forcing_tags_coerce_for_concrete_targets() {
    // Concrete primitives (i64/bool/f64 ...) bypass `deserialize_any`,
    // so the core-schema type tags (`!!int`, `!!float`, `!!bool`) had
    // to be resolved in each concrete deserialize method. Before the
    // fix, `from_str::<i64>("!!int 5")` etc. failed with
    // `invalid type: tagged value, expected i64`.
    assert_eq!(from_str::<i64>("!!int 5").unwrap(), 5);
    // `!!int` forces integer resolution even on a quoted scalar.
    assert_eq!(from_str::<i64>(r##"!!int "5""##).unwrap(), 5);
    assert_eq!(from_str::<u32>("!!int 42").unwrap(), 42);
    assert_eq!(from_str::<f64>("!!float 5").unwrap(), 5.0);
    assert_eq!(from_str::<bool>("!!bool true").unwrap(), true);
    // `!!str` forces a string, so numeric/bool targets must be rejected.
    assert!(from_str::<i64>("!!str 5").is_err());
    assert!(from_str::<bool>("!!str true").is_err());
    assert_eq!(from_str::<String>("!!str 5").unwrap(), "5");
}

#[test]
fn test_tagged_scalar_as_string_uses_content_not_tag_name() {
    // `Value::as_str()` used to return the tag's own name (e.g.
    // `"<tag:yaml.org,2002:str>"`) instead of the tagged scalar's
    // content for any tagged value, which corrupted map keys and
    // string fields built from a tagged scalar.
    #[derive(Deserialize, Debug, PartialEq)]
    struct S {
        key: String,
    }
    let got: S = from_str("key: !!str value\n").unwrap();
    assert_eq!(
        got,
        S {
            key: "value".to_string()
        }
    );

    let got: std::collections::BTreeMap<String, i32> =
        from_str("!!str a: 1\nb: 2\n").unwrap();
    assert_eq!(got.get("a"), Some(&1));
    assert_eq!(got.get("b"), Some(&2));
}

#[test]
fn test_quoted_numeric_and_bool_like_scalars_are_not_coerced() {
    // `is_bool`/`is_integer`/`is_signed_integer`/`is_float` (and the
    // `as_bool`/`as_i64`/`as_u64`/`as_f64` parsers `deserialize_any`,
    // `deserialize_bool` etc. use) never checked `scalar_style`, so a
    // quoted scalar like `"true"` or `"42"` was auto-detected as a
    // bool/number instead of staying a string, unlike `is_null` which
    // already required a plain scalar. This matches `serde_yaml`:
    // quoted scalars are always plain strings when deserialized
    // generically, ...
    let got: Value = from_str("a: \"true\"\nb: \"42\"\nc: \"1.5\"\n").unwrap();
    let a = got.get("a").unwrap();
    assert!(a.as_bool().is_err());
    assert_eq!(a.as_str().unwrap(), "true");
    let b = got.get("b").unwrap();
    assert!(b.as_i64().is_err());
    assert_eq!(b.as_str().unwrap(), "42");
    let c = got.get("c").unwrap();
    assert!(c.as_f64().is_err());
    assert_eq!(c.as_str().unwrap(), "1.5");

    // ... and error rather than silently coerce when the target field
    // has a concrete, incompatible type.
    #[derive(Deserialize, Debug)]
    struct Flag {
        #[allow(dead_code)]
        a: bool,
    }
    assert!(from_str::<Flag>("a: \"true\"\n").is_err());

    #[derive(Deserialize, Debug)]
    struct Num {
        #[allow(dead_code)]
        b: i64,
    }
    assert!(from_str::<Num>("b: \"42\"\n").is_err());
}

#[test]
fn test_yaml_parse_option_defaults() {
    // `YamlParseOption::default()` must match the hardcoded resource
    // limits used by `from_str`/`from_reader`. The node cap is kept
    // deliberately low enough that a near-limit anchor/alias document
    // cannot make the composer spend seconds materializing and cloning
    // hundreds of thousands of nodes.
    let option = YamlParseOption::default();
    assert_eq!(option.max_depth, 128);
    assert_eq!(option.max_nodes, 100_000);
}

#[test]
fn test_from_str_with_opt_respects_custom_max_depth() {
    // A `max_depth` tighter than the default must reject input that
    // would otherwise parse fine, proving the option is actually
    // threaded into both the parser's and the composer's depth checks
    // instead of the option being silently ignored.
    let option = YamlParseOption {
        max_depth: 2,
        ..Default::default()
    };
    let err = from_str_with_opt::<Value>("[[[[1]]]]", option).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::RecursionLimitExceeded);
}

#[test]
fn test_from_str_with_opt_custom_max_depth_allows_shallow_input() {
    // The same tight `max_depth` must still accept input nested within
    // that limit, proving it is not simply always rejecting.
    let option = YamlParseOption {
        max_depth: 2,
        ..Default::default()
    };
    let got: Value = from_str_with_opt("[1, 2]", option).unwrap();
    assert_eq!(got, from_str::<Value>("[1, 2]").unwrap());
}

#[test]
fn test_from_str_with_opt_respects_custom_max_nodes() {
    // A `max_nodes` tighter than the default must reject a document
    // that composes more nodes than the budget allows.
    let option = YamlParseOption {
        max_nodes: 2,
        ..Default::default()
    };
    let err = from_str_with_opt::<Value>("[1, 2, 3]", option).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::AliasExpansionLimitExceeded);
}

#[test]
fn test_from_str_with_opt_custom_max_nodes_allows_small_input() {
    let option = YamlParseOption {
        max_nodes: 2,
        ..Default::default()
    };
    let got: Value = from_str_with_opt("1", option).unwrap();
    assert_eq!(got, from_str::<Value>("1").unwrap());
}

#[test]
fn test_from_reader_with_opt_respects_custom_max_input_bytes() {
    // A reader delivering more than `max_input_bytes` must be rejected
    // with `InputTooLarge` before parsing is even attempted, instead
    // of being buffered into memory in full.
    let option = YamlParseOption {
        max_input_bytes: 4,
        ..Default::default()
    };
    let err = from_reader_with_opt::<_, Value>("12345".as_bytes(), option)
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InputTooLarge);
}

#[test]
fn test_from_reader_with_opt_max_input_bytes_allows_input_at_the_limit() {
    // Input of exactly `max_input_bytes` must still be accepted (the
    // limit is inclusive), proving the one-extra-byte read used to
    // detect an overlong stream does not off-by-one reject it.
    let option = YamlParseOption {
        max_input_bytes: 4,
        ..Default::default()
    };
    let got: Value = from_reader_with_opt("1234".as_bytes(), option).unwrap();
    assert_eq!(got, from_str::<Value>("1234").unwrap());
}

#[test]
fn test_from_reader_default_has_no_input_size_cap() {
    // `from_reader` (without `_with_opt`) must keep its historical,
    // unbounded behavior: `YamlParseOption::default().max_input_bytes`
    // is 0, meaning no limit.
    assert_eq!(YamlParseOption::default().max_input_bytes, 0);
    let long_input = "a".repeat(10_000);
    let got: String = crate::from_reader(long_input.as_bytes()).unwrap();
    assert_eq!(got, long_input);
}

#[test]
fn test_leading_bom_is_stripped_before_the_first_token() {
    // A leading UTF-8 BOM (`U+FEFF`) is not part of the document's
    // content (YAML 1.2.2 SPEC, 2.1.1). Before the fix, it merged into
    // the first token, turning the key `a` of `\u{feff}a: 1` into the
    // spurious key `"\u{feff}a"`.
    let bom = '\u{feff}';

    // The BOM on a block-map key must not leak into the key.
    let map = format!("{bom}a: 1");
    let v: Value = from_str(&map).unwrap();
    assert_eq!(v, from_str::<Value>("a: 1").unwrap());
    assert!(
        v.get("\u{feff}a").is_none(),
        "BOM must not leak into the key"
    );
    assert!(v.get("a").is_some(), "key must be the bare `a`");

    // The BOM on a plain scalar must not corrupt the value.
    let scalar = format!("{bom}42");
    let v2: Value = from_str(&scalar).unwrap();
    assert_eq!(v2.as_i64().unwrap(), 42);

    // A BOM *inside* a value is ordinary content, not a stream BOM.
    let mid = format!("a: {bom}b");
    let v3: Value = from_str(&mid).unwrap();
    assert_eq!(v3.get("a").unwrap().as_str().unwrap(), "\u{feff}b");
}

#[test]
fn test_bare_radix_prefixes_are_strings() {
    // `0x`, `0o` and `0b` without digits are not integers (the Core
    // Schema requires at least one digit); they are ordinary strings.
    for s in ["0x", "0o", "0b", "0X", "0O", "0B"] {
        let value = crate::Value::from_str(s).unwrap();
        assert!(!value.is_integer(), "{s:?}");
        assert!(!value.is_signed_integer(), "{s:?}");
        let got: Value = from_str(s).unwrap();
        assert_eq!(got.as_str().unwrap(), s);
    }
}

#[test]
fn test_integer_spellings_are_not_floats() {
    // The Core Schema resolves int before float (YAML 1.2.2 SPEC,
    // 10.3), so an integer spelling must not report `is_float`.
    for s in ["0", "42", "-42", "+42", "0x10", "0o20", "0b10", "-0x10"] {
        let value = crate::Value::from_str(s).unwrap();
        assert!(
            value.is_integer() || value.is_signed_integer(),
            "{s:?} should be an integer"
        );
        assert!(!value.is_float(), "{s:?} should not be a float");
    }
    // Genuine float spellings still report as floats.
    for s in ["1.5", "-2.5", "+0.5", "5.", ".5", "1e3", "1.5E-2"] {
        let value = crate::Value::from_str(s).unwrap();
        assert!(value.is_float(), "{s:?} should be a float");
        assert!(!value.is_integer(), "{s:?} should not be an integer");
    }
}

#[test]
fn test_bare_dot_is_not_a_float() {
    // The Core Schema float production requires a digit after the dot
    // when there are no leading digits (`.5`), so `.`, `+.`, `-.` and
    // `.e5` are ordinary strings (YAML 1.2.2 SPEC, 10.3.2).
    for s in [".", "+.", "-.", ".e5", "+.e5", "-.e5"] {
        let value = crate::Value::from_str(s).unwrap();
        assert!(!value.is_float(), "{s:?} should not be a float");
        assert!(value.as_f64().is_err(), "{s:?} should not parse as f64");
        assert_eq!(value.as_str().unwrap(), s);

        // The serde path used to select f64 and then fail because the
        // malformed spelling cannot be parsed as a number.
        let got: Value = from_str(s).unwrap();
        assert_eq!(got.as_str().unwrap(), s);
    }

    // A dot with digits on either side, or an exponent after an
    // integer, is still a float.
    for s in [".5", "+.5", "-.5", "5.", "5.e3", "1e3"] {
        let value = crate::Value::from_str(s).unwrap();
        assert!(value.is_float(), "{s:?} should be a float");
    }
}
