# native Claude context fixture

`assistant.jsonl` is a metadata projection of the real Claude Code 2.1.319 Haiku
response captured from native stdout.
It preserves model, usage and parent-null identity. Session/message IDs become
`parent`/`request`; content becomes an empty list. This intentionally contains no prompt
or response content.

Native input was 2 uncached + 44,880 cache creation + 0 cache reads = 44,882.
Assistant-message output was 4; final result usage reported 34 including thinking.
The parser preserves the assistant-message output rather than relabelling cumulative
result output as last-request output. This fixture does not certify current buffered
occupancy or Claude request gating. A modified child identity tests exclusion.
