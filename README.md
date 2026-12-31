# rmsd_yaml

A pure-Rust YAML serializer and deserializer implementing the
[`serde`](https://serde.rs) traits. Single-document APIs target
`serde_yaml` compatibility. Incremental multi-document parsing uses the
lending `BorrowedDeserializer` API.

## Features

- YAML 1.2.2 support
- API similar to serde-yaml
- Multi-document stream parsing and dumping
- Incremental parser and lending document deserializer
- No `unsafe` code; no C bindings

## Quick start

```rust
use rmsd_yaml::{from_str, to_string};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, PartialEq, Debug)]
struct Config {
    name: String,
    retries: u32,
    tags: Vec<String>,
}

let config = Config {
    name: "alpha".into(),
    retries: 3,
    tags: vec!["fast".into(), "stable".into()],
};

// Serialize.
let yaml = to_string(&config)?;
assert_eq!(
    yaml,
    "name: alpha\nretries: 3\ntags:\n  - fast\n  - stable\n"
);

// Deserialize.
let back: Config = from_str(&yaml)?;
assert_eq!(back, config);
# Ok::<(), rmsd_yaml::Error>(())
```

## Working with the value model

`Value` mirrors the YAML document tree, including tags:

```rust
use rmsd_yaml::{from_str, ValueData};

let value = from_str::<Value>("a: 1\nb: [x, y]\n")?;
match &value.data {
    ValueData::Map(map) => {
        assert!(map.contains_key(&"a".into()));
    }
    _ => unreachable!(),
}
# Ok::<(), rmsd_yaml::Error>(())
```

## Multi-document streams

`BorrowedDeserializer` incrementally yields one borrowed document at a
time. A document keeps the stream mutably borrowed until it is
deserialized or dropped:

```rust
use rmsd_yaml::{BorrowedDeserializer, Value};
use serde::Deserialize;

let input = "---\nname: first\n---\nname: second\n";
let mut documents = BorrowedDeserializer::from_str(input)?;
while let Some(document) = documents.next_document()? {
    let value = Value::deserialize(document)?;
    println!("{value:?}");
}
# Ok::<(), rmsd_yaml::Error>(())
```

`ReaderDeserializer` offers the same document-at-a-time workflow for
reader input. It buffers only the document currently being assembled,
not the complete stream.

Dumping multiple documents into one stream uses `Serializer`; the
first document follows the normal options and later documents are
separated with `---`:

```rust
use rmsd_yaml::Serializer;

let mut serializer = Serializer::new(Vec::new());
serializer.serialize(&vec![1, 2])?;
serializer.serialize(&vec![3])?;
assert_eq!(serializer.into_inner(), b"- 1\n- 2\n---\n- 3\n".to_vec());
# Ok::<(), rmsd_yaml::Error>(())
```

`from_str` and `from_reader` remain single-document APIs and reject a
stream with more than one document.

## Serialization options

```rust
use rmsd_yaml::{to_string_with_opt, YamlSerializeOption};

let yaml = to_string_with_opt(
    &vec![1, 2],
    YamlSerializeOption {
        leading_start_indicator: true, // emit a leading `---`
        indent_count: 2,
        max_width: 80,
        ..Default::default()
    },
)?;
# Ok::<(), rmsd_yaml::Error>(())
```

## Limitations

* `from_str`/`from_reader` reject multi-document streams with
  `ErrorKind::NoSupportMultipleDocuments`; use `BorrowedDeserializer`
  for those.
* `BorrowedDeserializer` can borrow direct plain scalars and unescaped
  quoted scalars. Folded, multiline, escaped, and block scalars remain
  owned because their decoded text differs from the input slice.
* `ReaderDeserializer` uses owned scalars and buffers the current
  document while it is being assembled.
* Byte-identical round-trip is not promised. `Value::to_string()`
  re-emits parsed documents as faithfully as supported, but
  yaml-test-suite corner cases requiring extensive design changes
  are unsupported.
* Tagged YAML is not supported when deserializing into generic `any`
  targets without `visit_enum`. Tagged nodes are supported by `Value`
  and Rust enum targets.

## Performance benchmark

Run the release-mode benchmark against `serde_yaml` with:

```sh
cargo bench --bench performance
```

The benchmark runs 10 rounds, comparing `rmsd_yaml` with `serde_yaml`
in each round. A round fails when parsing throughput is below 30% of
`serde_yaml`, or serialization throughput is below 150% of
`serde_yaml`. Five or more failing rounds out of 10 fail the check.

## License

Apache-2.0
