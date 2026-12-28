# turborepo-hash

## Purpose

Hashing utilities for Turborepo cache keys. Uses Cap'n Proto for deterministic cross-platform serialization, then applies xxHash64 for fast hashing.

Lockfile-package canonical serialization and hashing live in the cycle-free
`turborepo-lockfile-hash` crate, and callers hash lockfile package pairs there
directly.

## Architecture

```
Input data (env vars, file contents, task config)
    └── Cap'n Proto serialization (deterministic)
        └── xxHash64
            └── Cache key (hash string)
```

Key types:
- `TurboHash` trait - Implemented by types that contribute to cache keys
- `TaskHashable` - Task-specific inputs for hashing
- `GlobalHashable` - Repository-wide inputs

## Notes

Cap'n Proto's canonical form ensures identical inputs produce identical hashes across platforms and Rust/Go implementations (historical). xxHash64 provides fast, high-quality hashing for the serialized data.

`src/canonical.rs` writes that canonical form directly for the cache-key structs, so the crate carries neither the `capnp` runtime nor generated bindings. The bytes it produces are the cache format: a change to an offset, an element size or a truncation rule changes every existing task hash.
