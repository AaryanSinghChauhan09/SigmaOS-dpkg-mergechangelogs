# SigmaOS-dpkg-mergechangelogs

`dpkg-mergechangelogs`-compatible 3-way merger for Debian changelog files
(`debian/changelog`). Merges an old changelog with two new revisions and
writes the merged result to stdout or an output file.

## Usage

```
dpkg-mergechangelogs [options] <old> <new-a> <new-b> [<out-file>]
```

Options: `-m`/`--merge-prereleases`, `--merge-unreleased`,
`-?`/`--help`, `--version` (Getopt::Long `posix_default bundling_values
no_ignorecase` semantics — exact/prefix long matches only).

Inputs may be plain text or `.gz`/`.bz2`/`.lzma`/`.xz` compressed
(extension-based decompression via the same external tools);
`-` reads stdin.

## Fidelity notes

Faithful port of the reference perl implementation including
`Dpkg::Changelog::Debian` parsing (headers, change items, trailers,
ancient-format tails, `;; Local variables:`/`vim:` terminators),
`Dpkg::Version` epoch/version/revision comparison, `Time::Piece`
strptime trailer-date validation, perl warning formats (including
`Use of uninitialized value` diagnostics with real line numbers),
`$!`-based `die` exit statuses, and the upstream quirk that the
`Algorithm::Merge` fallback emits `<<<<<<<`/`=======`/`>>>>>>>`
conflict blocks for change data without setting exit status 1 —
only trailer/header/tail conflicts do.
