# Upstream provenance

The Rust Move bytecode parser, verifier, model, stackless bytecode pipeline,
and decompiler in this directory are vendored from:

- Repository: `https://github.com/MystenLabs/sui`
- Commit: `26c78168d2be95e0686b8a604b3ad0ec763829c2`
- Source root: `external-crates/move`
- License: Apache-2.0 (see `LICENSE`)

Only the transitive crate closure needed by `move-decompiler` is included.
Upstream tests, benchmarks, and snapshots were omitted from the deployment
vendor tree. `move-regex-borrow-graph::tests` and
`move-package-alt::test_utils` are gated with `cfg(test)` because those omitted
public test modules are not part of the production dependency graph.

The application uses the non-optimizing bytecode-to-stackless pipeline.
The vendored decompiler includes local changes to control-flow reconstruction,
evaluation order, enum unpacking, lazy assertion arguments, generic constructors,
definition order and legacy syntax. It preserves literal-first comparisons.
See [the round-trip report](../../docs/decompiler-audit-2026-12-14.md) for the
separate Sui CLI revision used to rebuild and check the resulting source.
