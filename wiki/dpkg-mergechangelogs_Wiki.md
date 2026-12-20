# SigmaOS-dpkg-mergechangelogs Component Wiki

dpkg-mergechangelogs-compatible 3-way Debian changelog merger

## Overview

SigmaOS-dpkg-mergechangelogs is a SigmaOS component. **Language:** rust · **Tier:** 2 · **Stability:** beta

**Provides:** `dpkg-mergechangelogs` `sigmaos-dpkg-mergechangelogs`

**Depends on:** (none)

**License:** GPL-3.0-or-later · **Maturity:** Implemented

**Test evidence:** cargo test; 103/103 differential scenarios vs real dpkg-mergechangelogs; tests/build-deb.sh PASS

## Engineering principles

SigmaOS components follow fleet-wide rules: single responsibility,
fail-fast errors, secure defaults, SOLID/GRASP, DRY/KISS/YAGNI,
AAA + FIRST testing, SigmaOS identity only, GPL-3.0-or-later, and
`#![forbid(unsafe_code)]` outside kernel/driver modules.

## Development & verification

Run the build/test/lint gates before committing:

```sh
cargo build
cargo test
cargo clippy -- -D warnings
cargo fmt --check
```

See `AGENTS.md` and `COMPONENT.toml` for the full contract and agent rules.

## Roadmap

**Next milestone:** Algorithm::Merge parity when a merge driver is present

## See Also

- [Home](Home.md)
- [SigmaOS connector](https://github.com/AaryanSinghChauhan09/SigmaOS) — fleet registry and hub

---

*This page summarizes registry metadata; implementation details are established from the component repository's source, CI, and release evidence.*
