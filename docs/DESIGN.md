# TinyDB

## Scope
- Target: Linux x86-64, Rust, no dependencies.
- Mini SQL database in three layers: storage engine, query layer, TCP layer.
- Thread safe.

## Storage engine
- Fixed-size pages in a single file, accessed through a buffer pool.
- B+Tree for tables, rows in the leaves.
- WAL for atomic commits and crash recovery, with checkpoints into the main file.
- Concurrency: one writer, many readers.

## Query layer
- Hand written lexer and parser for a small SQL subset.
- Tree of iterators for execution.

## TCP layer
- Thread pool, simple binary protocol.

## Open questions
- Page size, page layout, eviction policy
- WAL frame format and checkpoint policy
- Reader tracking
- SQL subset and types
- Wire protocol
