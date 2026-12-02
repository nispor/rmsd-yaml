- Complete pull-parser coverage for complex block-map keys, node
  properties, aliases, and selected flow entries. These cases still
  use a bounded recursive fallback and can buffer one complex node.
- Truly streaming reader input: `Deserializer::from_reader` buffers the
  whole reader before parsing (the document iterator itself is lazy).
- Borrowed deserialization (`T: Deserialize<'de>` yielding `&str`)
  requires borrowing scalar slices from the input; scalars are owned
  `String`s today.
