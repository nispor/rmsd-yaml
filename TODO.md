- Bound retained alias data in reader mode. Anchored event subtrees are
  currently retained until the end of the document so aliases can be
  replayed after the corresponding source bytes have been compacted.
- Avoid re-parsing the buffered reader document after every additional
  chunk. This is currently bounded to one document but remains O(n²)
  for a document delivered in many very small reads.
- Avoid capturing a complete tagged node in the stream Serde adapter
  when exposing it through serde's enum mechanism.
