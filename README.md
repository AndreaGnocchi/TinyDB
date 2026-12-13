# TinyDB

A small SQL database written from scratch in Rust.

## Goals

- A storage engine built from scratch: fixed-size pages, a buffer pool, a B+Tree and a write-ahead log for atomic commits and crash recovery.
- A small SQL layer: a hand written lexer and parser for a subset of SQL, executed as a tree of iterators.
- A TCP server with a simple binary protocol, handled by a thread pool.
- Thread safe: one writer, many readers.
- Built with no dependencies.

## Status

Storage engine done (single-threaded): pager, buffer pool, B+Tree, WAL, transactions. Next: table layer, SQL parser, TCP.

## Documentation

Design notes live in [docs/DESIGN.md](docs/DESIGN.md).
Alongside them there is the documentation used to build this project [docs/DOCUMENTATION.md](docs/DOCUMENTATION.md)

## License

See [LICENSE](LICENSE).
