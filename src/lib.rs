#![forbid(unsafe_code)]

//! dpkg-mergechangelogs — faithful port of the reference Perl tool
//! (dpkg 1.22.x): Dpkg::Changelog::Debian parsing, Dpkg::Version
//! comparison, merge_block/merge_entries, and upstream quirks:
//!   * Algorithm::Merge absent → change conflicts emit markers but do
//!     NOT set the conflict exit code.
//!   * perl `die` exit statuses follow stale `$!` (ENOTTY=25 when the
//!     error is the process's first diagnostic).
//!   * Getopt::Long posix_default bundling_values no_ignorecase,
//!     exact long-option names only.
//!   * All file content handled as raw bytes (perl byte semantics).

use regex::bytes::Regex;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::io::{IsTerminal, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::process::{Command, Stdio};
use std::sync::LazyLock;

const PROGVERSION: &str = "1.22.6";

// ---------------------------------------------------------------------------
// Diagnostics — Dpkg::ErrorHandling report() + raw perl warnings
// ---------------------------------------------------------------------------

struct Ctx {
    progname: Vec<u8>,
    /// $0 — invocation path, used by perl `warn` diagnostics.
    prog: Vec<u8>,
    use_color: bool,
    /// perl `$!` model: ENOTTY(25) after the first report()'s tty ioctl.
    bang: i32,
    diag_emitted: bool,
}

fn perl_prog_str(prog: &[u8]) -> String {
    String::from_utf8_lossy(prog).into_owned()
}

fn perl_warn_prog_eq(prog: &[u8], line: u32) -> Vec<u8> {
    format!(
        "Use of uninitialized value in string eq at {} line {}.",
        perl_prog_str(prog),
        line
    )
    .into_bytes()
}

fn perl_warn_subst(prog: &[u8], var: &str, line: u32) -> Vec<u8> {
    format!(
        "Use of uninitialized value ${} in substitution (s///) at {} line {}.",
        var,
        perl_prog_str(prog),
        line
    )
    .into_bytes()
}

impl Ctx {
    fn report(&mut self, name: &str, color: &str, msg: &[u8]) {
        if !self.diag_emitted {
            self.diag_emitted = true;
            self.bang = 25; // ioctl(2) ENOTTY inside setup_color
        }
        let mut out = Vec::new();
        if self.use_color {
            out.extend_from_slice(b"\x1b[1m");
            out.extend_from_slice(&self.progname);
            out.extend_from_slice(b": \x1b[0m");
        } else {
            out.extend_from_slice(&self.progname);
            out.extend_from_slice(b": ");
        }
        if self.use_color {
            out.extend_from_slice(b"\x1b[");
            out.extend_from_slice(color.as_bytes());
            out.extend_from_slice(b"m");
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(b"\x1b[0m");
        } else {
            out.extend_from_slice(name.as_bytes());
        }
        out.extend_from_slice(b": ");
        out.extend_from_slice(msg);
        out.push(b'\n');
        let _ = std::io::stderr().write_all(&out);
    }
    fn warning(&mut self, msg: &[u8]) {
        self.report("warning", "1;33", msg);
    }
    /// Raw perl `warn` — prints every occurrence (no dedup).
    fn perl_warn(&mut self, msg: &[u8]) {
        let mut out = msg.to_vec();
        out.push(b'\n');
        let _ = std::io::stderr().write_all(&out);
    }
    /// syserr: die report(ERROR, "$msg: $!") — bang=errno set by failed op.
    fn syserr(&mut self, msg: &[u8], errno: i32) -> ! {
        let mut full = msg.to_vec();
        full.extend_from_slice(b": ");
        full.extend_from_slice(errno_string(errno).as_bytes());
        self.report("error", "1;31", &full);
        let code = if self.bang != 0 { self.bang } else { 255 };
        std::process::exit(code);
    }
    fn usageerr(&mut self, msg: &[u8]) -> ! {
        self.report("error", "1;31", msg);
        let _ = std::io::stderr().write_all(b"\nUse --help for program usage information.\n");
        std::process::exit(2);
    }
}

fn errno_string(errno: i32) -> String {
    match errno {
        2 => "No such file or directory".into(),
        13 => "Permission denied".into(),
        21 => "Is a directory".into(),
        9 => "Bad file descriptor".into(),
        5 => "Input/output error".into(),
        28 => "No space left on device".into(),
        36 => "File name too long".into(),
        40 => "Too many levels of symbolic links".into(),
        _ => errno.to_string(),
    }
}

fn bstr(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

// ---------------------------------------------------------------------------
// Regexes — regex::bytes with (?-u) ASCII classes (perl byte semantics)
// ---------------------------------------------------------------------------

static RE_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    // perl /x keeps literal spaces inside [] classes; regex x-mode strips
    // them, so the version class spells the space as \x20 to stay faithful.
    Regex::new(r"(?xi-u)^(\w[-+0-9a-z.]*)\ \(([^\(\)\x20\t]+)\)((?:\s+[-+0-9a-z.]+)+)\;(.*?)\s*$")
        .unwrap()
});

static RE_TRAILER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?x-u)^\ \-\-\ (.*)\ <(.*)>(\ \ ?)( ((\w+)\,\s*)? (\d{1,2}\s+(\w+)\s+\d{4}\s+\d{1,2}:\d\d:\d\d\s+[-+]\d{4}) )\s*$",
    )
    .unwrap()
});

static RE_LOCAL_VARS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i-u)^(?:;;\s*)?Local variables:").unwrap());
static RE_VIM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i-u)^vim:").unwrap());
static RE_RCS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?-u)^\$\w+:.*\$").unwrap());
static RE_COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?-u)^# ").unwrap());
static RE_C_COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?-u)^/\*.*\*/").unwrap());
static RE_NONSPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?-u)\S").unwrap());
static RE_HEAD_NONS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?-u)^\S").unwrap());
static RE_BAD_TRAILER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?-u)^ --").unwrap());
static RE_CHANGE_DATA: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?-u)^\s{2,}\S").unwrap());
static RE_OPT_KV: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i-u)^([-0-9a-z]+)=\s*(.*\S)$").unwrap());
static RE_URGENCY_VAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i-u)^([-0-9a-z]+)((\s+.*)?)$").unwrap());
static RE_XFIELD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i-u)^X[BCS]+-").unwrap());
static RE_DATE_PARTS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u)^(\d{1,2})\s+(\w+)\s+(\d{4})\s+(\d{1,2}):(\d\d):(\d\d)\s+([-+])(\d{4})$")
        .unwrap()
});

/// ancient_delimiter_re — compact transliteration (no x-mode so class
/// whitespace stays literal, matching perl /x class semantics).
static RE_ANCIENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i-u)^",
        r"(?:",
        r"(?:\w+\s+\w+\s+\d{1,2} \d{1,2}:\d{1,2}:\d{1,2}\s+[\w\s]*\d{4})\s+(?:.*)\s+[<\(](?:.*)[\)>]",
        r"|",
        r"(?:\w+\s+\w+\s+\d{1,2},?\s*\d{4})\s+(?:.*)\s+[<\(](?:.*)[\)>]",
        r"|",
        r"(?:\w[-+0-9a-z.]*) \([^\(\) \t]+\)\;?",
        r"|",
        r"(?:[\w.+-]+)[- ](?:\S+) Debian (?:\S+)",
        r"|",
        r"Changes from version (?:.*) to (?:.*):",
        r"|",
        r"Changes for [\w.+-]+-[\w.+-]+:?\s*$",
        r"|",
        r"Old Changelog:\s*$",
        r"|",
        r"(?:\d+:)?\w[\w.+~-]*:?\s*$",
        r")"
    ))
    .unwrap()
});

// ---------------------------------------------------------------------------
// Dpkg::Version
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Version {
    epoch: String,
    /// perl-undef only when constructed via new(undef)
    version: Option<String>,
    revision: String,
    no_epoch: bool,
    no_revision: bool,
}

impl Version {
    fn new(s: &str) -> Self {
        // /^([^:]*):(.+)$/ — epoch split needs non-empty rest
        let (epoch, rest, no_epoch) = match s.find(':') {
            Some(i) if i + 1 < s.len() => (s[..i].to_string(), s[i + 1..].to_string(), false),
            _ => ("0".to_string(), s.to_string(), true),
        };
        let (version, revision, no_revision) = match rest.rfind('-') {
            Some(i) => (rest[..i].to_string(), rest[i + 1..].to_string(), false),
            None => (rest, "0".to_string(), true),
        };
        Self {
            epoch,
            version: Some(version),
            revision,
            no_epoch,
            no_revision,
        }
    }

    /// Dpkg::Version->new(undef): regexes warn (105/112), version stays undef.
    fn new_undef() -> Self {
        Self {
            epoch: "0".into(),
            version: None,
            revision: "0".into(),
            no_epoch: true,
            no_revision: true,
        }
    }
    fn as_string(&self) -> String {
        let mut s = String::new();
        if !self.no_epoch {
            s.push_str(&self.epoch);
            s.push(':');
        }
        if let Some(v) = &self.version {
            s.push_str(v);
        }
        if !self.no_revision {
            s.push('-');
            s.push_str(&self.revision);
        }
        s
    }
}

fn split_digits(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_digit: Option<bool> = None;
    for c in s.chars() {
        let d = c.is_ascii_digit();
        if let Some(cd) = cur_digit {
            if cd != d {
                out.push(std::mem::take(&mut cur));
            }
        }
        cur_digit = Some(d);
        cur.push(c);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn char_order(c: char) -> i64 {
    if c == '~' {
        -1
    } else if c.is_ascii_digit() {
        c as i64 - '0' as i64 + 1
    } else if c.is_ascii_alphabetic() {
        c as i64
    } else {
        c as i64 + 256
    }
}

fn version_compare_string(a: &str, b: &str) -> i32 {
    let va: Vec<i64> = a.chars().map(char_order).collect();
    let vb: Vec<i64> = b.chars().map(char_order).collect();
    for i in 0..va.len().max(vb.len()) {
        let (x, y) = (
            va.get(i).copied().unwrap_or(0),
            vb.get(i).copied().unwrap_or(0),
        );
        if x != y {
            return if x > y { 1 } else { -1 };
        }
    }
    0
}

fn cmp_digit_str(a: &str, b: &str) -> i32 {
    let ta = a.trim_start_matches('0');
    let tb = b.trim_start_matches('0');
    let ta = if ta.is_empty() { "0" } else { ta };
    let tb = if tb.is_empty() { "0" } else { tb };
    ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb)) as i32
}

fn compare_part(a: &str, b: &str) -> i32 {
    let va = split_digits(a);
    let vb = split_digits(b);
    for i in 0..va.len().max(vb.len()) {
        let (raw_a, raw_b) = (
            va.get(i).map(|s| s.as_str()).unwrap_or(""),
            vb.get(i).map(|s| s.as_str()).unwrap_or(""),
        );
        if raw_a.is_empty() && raw_b.is_empty() {
            return 0;
        }
        let x = if raw_a.is_empty() { "0" } else { raw_a };
        let y = if raw_b.is_empty() { "0" } else { raw_b };
        let cmp = if x.chars().all(|c| c.is_ascii_digit()) && y.chars().all(|c| c.is_ascii_digit())
        {
            cmp_digit_str(x, y)
        } else {
            version_compare_string(x, y)
        };
        if cmp != 0 {
            return cmp.clamp(-1, 1);
        }
    }
    0
}

impl Version {
    /// epoch/version/revision compare; `ver_cmp` emits perl warnings for
    /// undef version parts (Version.pm line 410) — caller supplies ctx.
    fn version_is_undef(&self) -> bool {
        self.version.is_none()
    }
}

fn version_check(v: &Version, str_form: &str) -> Result<(), String> {
    if str_form.is_empty() {
        return Err("version number cannot be empty".into());
    }
    if v.epoch.is_empty() {
        return Err("epoch part of the version number cannot be empty".into());
    }
    if v.version.as_deref().is_none_or(|x| x.is_empty()) {
        return Err("upstream version cannot be empty".into());
    }
    if v.revision.is_empty() {
        return Err("revision cannot be empty".into());
    }
    if !v
        .version
        .as_deref()
        .and_then(|x| x.chars().next())
        .map(|c| c.is_ascii_digit())
        .unwrap_or(false)
    {
        return Err("version number does not start with digit".into());
    }
    for c in str_form.chars() {
        if !matches!(c, '-' | '+' | ':' | '.' | '~') && !c.is_ascii_alphanumeric() {
            return Err(format!("version number contains illegal character '{}'", c));
        }
    }
    if !v.epoch.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!(
            "epoch part of the version number is not a number: '{}'",
            v.epoch
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Entry
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct Entry {
    header: Option<Vec<u8>>,
    changes: Vec<Vec<u8>>,
    trailer: Option<Vec<u8>>,
    blank_after_header: Vec<Vec<u8>>,
    blank_after_changes: Vec<Vec<u8>>,
    blank_after_trailer: Vec<Vec<u8>>,
    header_version: Option<Version>,
    header_dists: Option<Vec<String>>,
}

impl Entry {
    fn is_empty(&self) -> bool {
        self.header.is_none() && self.trailer.is_none() && self.changes.is_empty()
    }
    fn output(&self) -> Vec<u8> {
        let mut s = Vec::new();
        if let Some(h) = &self.header {
            s.extend_from_slice(h);
            s.push(b'\n');
        }
        for l in &self.blank_after_header {
            s.extend_from_slice(l);
            s.push(b'\n');
        }
        for l in &self.changes {
            s.extend_from_slice(l);
            s.push(b'\n');
        }
        for l in &self.blank_after_changes {
            s.extend_from_slice(l);
            s.push(b'\n');
        }
        if let Some(t) = &self.trailer {
            s.extend_from_slice(t);
            s.push(b'\n');
        }
        for l in &self.blank_after_trailer {
            s.extend_from_slice(l);
            s.push(b'\n');
        }
        s
    }
}

enum PartRef<'a> {
    Str(Option<&'a [u8]>),
    Lines(&'a [Vec<u8>]),
}

impl Entry {
    fn part<'a>(&'a self, name: &str) -> PartRef<'a> {
        match name {
            "header" => PartRef::Str(self.header.as_deref()),
            "trailer" => PartRef::Str(self.trailer.as_deref()),
            "changes" => PartRef::Lines(&self.changes),
            "blank_after_header" => PartRef::Lines(&self.blank_after_header),
            "blank_after_changes" => PartRef::Lines(&self.blank_after_changes),
            "blank_after_trailer" => PartRef::Lines(&self.blank_after_trailer),
            _ => PartRef::Str(None),
        }
    }
}

// ---------------------------------------------------------------------------
// field_capitalize
// ---------------------------------------------------------------------------

fn field_capitalize(field: &str) -> String {
    let f = field.to_lowercase();
    let known = match f.as_str() {
        "butautomaticupgrades" => Some("ButAutomaticUpgrades"),
        "md5sum" => Some("MD5sum"),
        "no-support-for-architecture-all" => Some("No-Support-for-Architecture-all"),
        "notautomatic" => Some("NotAutomatic"),
        "sha1" => Some("SHA1"),
        "sha256" => Some("SHA256"),
        _ => None,
    };
    if let Some(k) = known {
        return k.to_string();
    }
    f.split('-')
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(first) => first.to_uppercase().collect::<String>() + c.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join("-")
}

// ---------------------------------------------------------------------------
// strptime validation (probed Time::Piece semantics)
// ---------------------------------------------------------------------------

const MONTH_ABBREV: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const MONTH_FULL: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const WEEK_DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

fn strptime_ok(datestr: &str) -> bool {
    let caps = match RE_DATE_PARTS.captures(datestr.as_bytes()) {
        Some(c) => c,
        None => return false,
    };
    let day: u32 = bstr(&caps[1]).parse().unwrap_or(999);
    if day > 31 {
        return false;
    }
    let month = bstr(&caps[2]);
    if !MONTH_ABBREV.iter().any(|m| m.eq_ignore_ascii_case(&month)) {
        return false;
    }
    let year: u32 = bstr(&caps[3]).parse().unwrap_or(0);
    if !(1900..=9999).contains(&year) {
        return false;
    }
    let hour: u32 = bstr(&caps[4]).parse().unwrap_or(99);
    let min: u32 = bstr(&caps[5]).parse().unwrap_or(99);
    let sec: u32 = bstr(&caps[6]).parse().unwrap_or(99);
    !(hour > 23 || min > 59 || sec > 59)
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Changelog {
    entries: Vec<Entry>,
    unparsed_tail: Option<Vec<u8>>,
}

struct Line<'a> {
    text: &'a [u8],  // without trailing \n
    next_pos: usize, // byte offset just after this line's \n (or EOF)
}

struct Parser<'a> {
    ctx: &'a mut Ctx,
    file: Vec<u8>, // description used in warnings
    is_stdin: bool,
}

impl<'a> Parser<'a> {
    fn parse_error(&mut self, line_nr: usize, error: &[u8], line: Option<&[u8]>) {
        // warning("%20s(l$line_nr): $error[\nLINE: $line]", $file)
        let mut msg = Vec::new();
        let fs = bstr(&self.file);
        msg.extend_from_slice(format!("{:>20}", fs).as_bytes());
        msg.extend_from_slice(format!("(l{}): ", line_nr).as_bytes());
        msg.extend_from_slice(error);
        if let Some(l) = line {
            if l != b"0" {
                msg.extend_from_slice(b"\nLINE: ");
                msg.extend_from_slice(l);
            }
        }
        self.ctx.warning(&msg);
    }

    fn parse_header(&mut self, entry: &mut Entry, line: &[u8], line_nr: usize) {
        let caps = match RE_HEADER.captures(line) {
            Some(c) => c,
            None => {
                self.parse_error(
                    line_nr,
                    b"the header doesn't match the expected regex",
                    Some(line),
                );
                return;
            }
        };
        let ver_bytes = caps[2].to_vec();
        let dists_bytes = caps[3].to_vec();
        let options_bytes = caps[4].to_vec();
        let ver_str = bstr(&ver_bytes);
        let version = Version::new(&ver_str);
        let vstr = version.as_string();
        match version_check(&version, &vstr) {
            Ok(()) => entry.header_version = Some(version),
            Err(msg) => {
                let mut e = Vec::new();
                e.extend_from_slice(b"version '");
                e.extend_from_slice(vstr.as_bytes());
                e.extend_from_slice(b"' is invalid: ");
                e.extend_from_slice(msg.as_bytes());
                self.parse_error(line_nr, &e, Some(line));
            }
        }
        entry.header_dists = Some(
            bstr(&dists_bytes)
                .split([' ', '\t', '\n', '\x0b', '\x0c', '\r'])
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect(),
        );

        // $options =~ s/^\s+// ; split /\s*,\s*/
        let opt_str = bstr(&options_bytes);
        let opt_str = opt_str
            .trim_start_matches(|c: char| c.is_whitespace())
            .to_string();
        let opts = perl_split_comma(&opt_str);
        let mut seen: Vec<String> = Vec::new();
        for opt in opts {
            let opt_bytes = opt.as_bytes();
            let caps = match RE_OPT_KV.captures(opt_bytes) {
                Some(c) => c,
                None => {
                    let mut e = Vec::new();
                    e.extend_from_slice(b"bad key-value after ';': '");
                    e.extend_from_slice(opt_bytes);
                    e.push(b'\'');
                    self.parse_error(line_nr, &e, Some(line));
                    continue;
                }
            };
            let k = field_capitalize(&bstr(&caps[1]));
            let v = bstr(&caps[2]);
            if seen.contains(&k) {
                let e = format!("repeated key-value {}", k).into_bytes();
                self.parse_error(line_nr, &e, Some(line));
            } else {
                seen.push(k.clone());
            }
            let mut bad = false;
            let mut emsg = Vec::new();
            if k == "Urgency" {
                if !RE_URGENCY_VAL.is_match(v.as_bytes()) {
                    emsg.extend_from_slice(b"badly formatted urgency value: ");
                    emsg.extend_from_slice(v.as_bytes());
                    bad = true;
                }
            } else if k == "Binary-Only" {
                if v != "yes" {
                    emsg.extend_from_slice(b"bad binary-only value: ");
                    emsg.extend_from_slice(v.as_bytes());
                    bad = true;
                }
            } else if RE_XFIELD.is_match(k.as_bytes()) {
            } else {
                emsg.extend_from_slice(b"unknown key-value ");
                emsg.extend_from_slice(k.as_bytes());
                bad = true;
            }
            if bad {
                self.parse_error(line_nr, &emsg, Some(line));
            }
        }
    }

    fn parse_trailer(&mut self, _entry: &mut Entry, line: &[u8], line_nr: usize) {
        let caps = match RE_TRAILER.captures(line) {
            Some(c) => c,
            None => {
                self.parse_error(
                    line_nr,
                    b"the trailer doesn't match the expected regex",
                    Some(line),
                );
                return;
            }
        };
        // $3 blanks must eq '  '
        if &caps[3] != b"  " {
            self.parse_error(line_nr, b"badly formatted trailer line", Some(line));
        }
        // weekday check: $5 defined && $6 not in %week_day
        if caps.get(5).is_some() && !WEEK_DAYS.contains(&bstr(&caps[6]).as_str()) {
            let mut e = Vec::new();
            e.extend_from_slice(b"ignoring invalid week day '");
            e.extend_from_slice(&caps[6]);
            e.push(b'\'');
            self.parse_error(line_nr, &e, Some(line));
        }
        let datestr = bstr(&caps[7]);
        if !strptime_ok(&datestr) {
            let month = bstr(&caps[8]);
            if !MONTH_ABBREV.contains(&month.as_str()) {
                if let Some(idx) = MONTH_FULL.iter().position(|m| *m == month) {
                    let mut e = Vec::new();
                    e.extend_from_slice(b"uses full '");
                    e.extend_from_slice(&caps[8]);
                    e.extend_from_slice(b"' instead of abbreviated month name '");
                    e.extend_from_slice(MONTH_ABBREV[idx].as_bytes());
                    e.push(b'\'');
                    self.parse_error(line_nr, &e, Some(line));
                } else {
                    let mut e = Vec::new();
                    e.extend_from_slice(b"invalid abbreviated month name '");
                    e.extend_from_slice(&caps[8]);
                    e.push(b'\'');
                    self.parse_error(line_nr, &e, Some(line));
                }
            }
            let mut e = Vec::new();
            e.extend_from_slice(b"cannot parse non-conformant date '");
            e.extend_from_slice(&caps[7]);
            e.push(b'\'');
            self.parse_error(line_nr, &e, Some(line));
        }
    }

    fn parse(&mut self, text: &[u8]) -> (Changelog, usize) {
        let mut cl = Changelog::default();
        let mut expect = "first heading".to_string();
        let mut entry = Entry::default();
        let mut blanklines: Vec<Vec<u8>> = Vec::new();
        let mut unknowncounter = 1u32;

        // split into lines keeping byte offsets for file_slurp remainder
        let mut lines: Vec<Line> = Vec::new();
        let mut pos = 0usize;
        while pos < text.len() {
            let start = pos;
            while pos < text.len() && text[pos] != b'\n' {
                pos += 1;
            }
            let end = pos; // content end (before \n)
            if pos < text.len() {
                pos += 1; // consume \n
            }
            lines.push(Line {
                text: &text[start..end],
                next_pos: pos,
            });
        }
        // perl: empty input → no lines, $.=0

        let mut li = 0usize;
        let mut dot = 0usize; // $. — line number of last readline
        let mut broke_for_tail = false;
        while li < lines.len() {
            let l = &lines[li];
            let line = l.text;
            li += 1;
            dot = li;
            let line_nr = li;

            if RE_HEADER.is_match(line) {
                if expect != "first heading" && expect != "next heading or end of file" {
                    self.parse_error(
                        line_nr,
                        format!("found start of entry where expected {}", expect).as_bytes(),
                        Some(line),
                    );
                }
                if !entry.is_empty() {
                    cl.entries.push(std::mem::take(&mut entry));
                }
                entry.header = Some(line.to_vec());
                self.parse_header(&mut entry, line, line_nr);
                expect = "start of change data".to_string();
                blanklines.clear();
            } else if RE_LOCAL_VARS.is_match(line) {
                let rem = &text[l.next_pos..];
                let mut t = Vec::new();
                t.extend_from_slice(line);
                t.push(b'\n');
                t.extend_from_slice(rem); // // '' — undef→""
                cl.unparsed_tail = Some(t);
                if !rem.is_empty() {
                    dot = li + 1; // slurp counted as one line
                }
                broke_for_tail = true;
                break;
            } else if RE_VIM.is_match(line) {
                let rem = &text[l.next_pos..];
                let mut t = Vec::new();
                t.extend_from_slice(line);
                t.push(b'\n');
                t.extend_from_slice(rem);
                cl.unparsed_tail = Some(t);
                if !rem.is_empty() {
                    dot = li + 1;
                }
                broke_for_tail = true;
                break;
            } else if RE_RCS.is_match(line)
                || RE_COMMENT.is_match(line)
                || RE_C_COMMENT.is_match(line)
            {
                continue;
            } else if RE_ANCIENT.is_match(line) {
                let rem = &text[l.next_pos..];
                let mut t = Vec::new();
                t.extend_from_slice(line);
                t.push(b'\n');
                if rem.is_empty() {
                    // file_slurp → undef → concat warning at Debian.pm:188
                    let mut w = Vec::new();
                    w.extend_from_slice(
                        b"Use of uninitialized value in concatenation (.) or string at /usr/share/perl5/Dpkg/Changelog/Debian.pm line 188, ",
                    );
                    if self.is_stdin {
                        w.extend_from_slice(b"<STDIN>");
                    } else {
                        w.extend_from_slice(b"<$filehandle>");
                    }
                    w.extend_from_slice(format!(" line {}.", li).as_bytes());
                    self.ctx.perl_warn(&w);
                } else {
                    t.extend_from_slice(rem);
                    dot = li + 1;
                }
                cl.unparsed_tail = Some(t);
                broke_for_tail = true;
                break;
            } else if RE_HEAD_NONS.is_match(line) {
                self.parse_error(line_nr, b"badly formatted heading line", Some(line));
            } else if RE_TRAILER.is_match(line) {
                if expect != "more change data or trailer" {
                    self.parse_error(
                        line_nr,
                        format!("found trailer where expected {}", expect).as_bytes(),
                        Some(line),
                    );
                }
                entry.trailer = Some(line.to_vec());
                entry.blank_after_changes.extend(blanklines.clone());
                blanklines.clear();
                self.parse_trailer(&mut entry, line, line_nr);
                expect = "next heading or end of file".to_string();
            } else if RE_BAD_TRAILER.is_match(line) {
                self.parse_error(line_nr, b"badly formatted trailer line", Some(line));
            } else if RE_CHANGE_DATA.is_match(line) {
                if expect != "start of change data" && expect != "more change data or trailer" {
                    self.parse_error(
                        line_nr,
                        format!("found change data where expected {}", expect).as_bytes(),
                        Some(line),
                    );
                    if expect == "next heading or end of file" && !entry.is_empty() {
                        cl.entries.push(std::mem::take(&mut entry));
                        entry.header = Some(
                            format!(
                                "unknown (unknown{}) unknown; urgency=unknown",
                                unknowncounter
                            )
                            .into_bytes(),
                        );
                        unknowncounter += 1;
                    }
                }
                let mut ch = blanklines.clone();
                ch.push(line.to_vec());
                entry.changes.extend(ch);
                blanklines.clear();
                expect = "more change data or trailer".to_string();
            } else if !RE_NONSPACE.is_match(line) {
                if expect == "start of change data" {
                    entry.blank_after_header.push(line.to_vec());
                    continue;
                } else if expect == "next heading or end of file" {
                    entry.blank_after_trailer.push(line.to_vec());
                    continue;
                } else if expect != "more change data or trailer" {
                    self.parse_error(
                        line_nr,
                        format!("found blank line where expected {}", expect).as_bytes(),
                        None,
                    );
                }
                blanklines.push(line.to_vec());
            } else {
                self.parse_error(line_nr, b"unrecognized line", Some(line));
                if expect != "start of change data" && expect != "more change data or trailer" {
                    let mut ch = blanklines.clone();
                    ch.push(line.to_vec());
                    entry.changes.extend(ch);
                    blanklines.clear();
                    expect = "more change data or trailer".to_string();
                }
            }
        }
        let _ = broke_for_tail;

        if expect != "next heading or end of file" {
            self.parse_error(
                dot,
                format!("found end of file where expected {}", expect).as_bytes(),
                None,
            );
        }
        if !entry.is_empty() {
            cl.entries.push(entry);
        }
        (cl, dot)
    }
}

/// perl split /\s*,\s*/ on a string — interior empties kept, trailing
/// empties dropped, empty input → no fields.
fn perl_split_comma(s: &str) -> Vec<String> {
    if s.is_empty() {
        return Vec::new();
    }
    let b = s.as_bytes();
    let n = b.len();
    let is_ws = |c: u8| matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r');
    let mut fields = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < n {
        if b[i] == b',' {
            let mut sep_start = i;
            while sep_start > start && is_ws(b[sep_start - 1]) {
                sep_start -= 1;
            }
            fields.push(s[start..sep_start].to_string());
            i += 1;
            while i < n && is_ws(b[i]) {
                i += 1;
            }
            start = i;
        } else {
            i += 1;
        }
    }
    fields.push(s[start..].to_string());
    while fields.last().map(|f| f.is_empty()).unwrap_or(false) {
        fields.pop();
    }
    fields
}

// ---------------------------------------------------------------------------
// load() — Storable::load + Compression::FileHandle (extension-based)
// ---------------------------------------------------------------------------

struct LoadOut {
    changelog: Changelog,
}

fn decompress_file(ctx: &mut Ctx, path: &[u8], is_stdin: bool) -> LoadOut {
    let path_str = bstr(path);
    let comp: Option<Vec<&'static str>> = if path_str.ends_with(".gz") {
        Some(vec!["gunzip"])
    } else if path_str.ends_with(".bz2") {
        Some(vec!["bunzip2"])
    } else if path_str.ends_with(".lzma") {
        Some(vec!["unxz", "--format=lzma"])
    } else if path_str.ends_with(".xz") {
        Some(vec!["unxz", "-T0"])
    } else {
        None
    };

    if is_stdin {
        let mut buf = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut buf);
        let mut p = Parser {
            ctx,
            file: b"<standard input>".to_vec(),
            is_stdin: true,
        };
        let (cl, _) = p.parse(&buf);
        return LoadOut { changelog: cl };
    }

    let os_path = OsStr::from_bytes(path);

    if let Some(argv) = comp {
        // decompressor: file→child stdin, stdout→pipe, stderr inherited
        let file = match std::fs::File::open(os_path) {
            Ok(f) => f,
            Err(e) => {
                let errno = e.raw_os_error().unwrap_or(0);
                let mut m = Vec::new();
                m.extend_from_slice(b"cannot read ");
                m.extend_from_slice(path);
                ctx.bang = errno;
                ctx.syserr(&m, errno);
            }
        };
        let mut child = match Command::new(argv[0])
            .args(&argv[1..])
            .stdin(Stdio::from(file))
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                let errno = e.raw_os_error().unwrap_or(0);
                let mut m = Vec::new();
                m.extend_from_slice(b"cannot read ");
                m.extend_from_slice(path);
                ctx.syserr(&m, errno);
            }
        };
        let mut buf = Vec::new();
        if let Some(mut out) = child.stdout.take() {
            let _ = out.read_to_end(&mut buf);
        }
        use std::os::unix::process::ExitStatusExt;
        let status = child.wait().ok();
        // parse first (close check happens after)
        let mut p = Parser {
            ctx,
            file: path.to_vec(),
            is_stdin: false,
        };
        let (cl, _) = p.parse(&buf);
        // close($fh) → _cleanup → wait_end_process(nocheck) then manual
        // check: ok if exit 0 or killed by SIGPIPE; else subprocerr.
        let bad = match status {
            Some(st) if st.success() => None,
            Some(st) => {
                if st.signal() == Some(13) {
                    None // SIGPIPE tolerated (allow_sigpipe)
                } else if let Some(sig) = st.signal() {
                    Some(format!(" subprocess was killed by signal {}", sig))
                } else {
                    Some(format!(
                        " subprocess returned exit status {}",
                        st.code().unwrap_or(0)
                    ))
                }
            }
            None => Some(" subprocess failed with unknown status code 0".into()),
        };
        if let Some(suffix) = bad {
            let mut m = Vec::new();
            m.extend_from_slice(argv.join(" ").as_bytes());
            m.extend_from_slice(suffix.as_bytes());
            ctx.report("error", "1;31", &m);
            let ec = if ctx.bang != 0 { ctx.bang } else { 1 };
            std::process::exit(if ec != 0 { ec } else { 255 });
        }
        LoadOut { changelog: cl }
    } else {
        // uncompressed open '<'
        match std::fs::File::open(os_path) {
            Ok(mut f) => {
                let mut buf = Vec::new();
                let is_dir = std::fs::metadata(os_path)
                    .map(|m| m.is_dir())
                    .unwrap_or(false);
                if is_dir {
                    // perl: open ok; reads → nothing; close → EISDIR
                    let mut p = Parser {
                        ctx,
                        file: path.to_vec(),
                        is_stdin: false,
                    };
                    let (_cl, _) = p.parse(&[]);
                    let mut m = Vec::new();
                    m.extend_from_slice(b"cannot close ");
                    m.extend_from_slice(path);
                    ctx.bang = 21; // close() on dir → EISDIR
                    ctx.syserr(&m, 21);
                }
                let _ = f.read_to_end(&mut buf);
                let mut p = Parser {
                    ctx,
                    file: path.to_vec(),
                    is_stdin: false,
                };
                let (cl, _) = p.parse(&buf);
                LoadOut { changelog: cl }
            }
            Err(e) => {
                let errno = e.raw_os_error().unwrap_or(0);
                let mut m = Vec::new();
                m.extend_from_slice(b"cannot read ");
                m.extend_from_slice(path);
                ctx.bang = errno;
                ctx.syserr(&m, errno);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Merge engine
// ---------------------------------------------------------------------------

enum ResultItem {
    Text(Vec<u8>),
    Entry(Vec<u8>), // blessed entry output (ends with \n)
}

struct Merger<'a> {
    ctx: &'a mut Ctx,
    exitcode: i32,
    result: Vec<ResultItem>,
    merge_prereleases: bool,
    merge_unreleased: bool,
}

impl<'a> Merger<'a> {
    fn preprocess<'b>(&self, part: PartRef<'b>) -> Option<Vec<u8>> {
        match part {
            PartRef::Str(s) => s.map(|x| x.to_vec()),
            PartRef::Lines(l) => {
                let mut v = Vec::new();
                for (i, line) in l.iter().enumerate() {
                    if i > 0 {
                        v.push(b'\n');
                    }
                    v.extend_from_slice(line);
                }
                Some(v)
            }
        }
    }

    /// merge_block on preprocessed scalar values.
    fn merge_block_vals(
        &mut self,
        o: Option<Vec<u8>>,
        a: Option<Vec<u8>>,
        b: Option<Vec<u8>>,
    ) -> bool {
        if a.is_none() && b.is_none() {
            return true;
        }
        if let (Some(av), Some(bv)) = (&a, &b) {
            if av == bv {
                self.result.insert(0, ResultItem::Text(av.clone()));
                return true;
            }
        }
        if (a.is_some() && o.is_some() && a == o) || (a.is_none() && o.is_none()) {
            if let Some(bv) = b {
                self.result.insert(0, ResultItem::Text(bv));
            }
            return true;
        }
        if (b.is_some() && o.is_some() && b == o) || (b.is_none() && o.is_none()) {
            if let Some(av) = a {
                self.result.insert(0, ResultItem::Text(av));
            }
            return true;
        }
        false
    }

    /// merge_block on entry objects — eq via output() string compare.
    fn merge_block_entries(
        &mut self,
        o: Option<&Entry>,
        a: Option<&Entry>,
        b: Option<&Entry>,
    ) -> bool {
        let aout = a.map(|e| e.output());
        let bout = b.map(|e| e.output());
        let oout = o.map(|e| e.output());
        if aout.is_none() && bout.is_none() {
            return true;
        }
        if let (Some(av), Some(bv)) = (&aout, &bout) {
            if av == bv {
                self.result.insert(0, ResultItem::Entry(av.clone()));
                return true;
            }
        }
        if (aout.is_some() && oout.is_some() && aout == oout) || (aout.is_none() && oout.is_none())
        {
            if let Some(bv) = bout {
                self.result.insert(0, ResultItem::Entry(bv));
            }
            return true;
        }
        if (bout.is_some() && oout.is_some() && bout == oout) || (bout.is_none() && oout.is_none())
        {
            if let Some(av) = aout {
                self.result.insert(0, ResultItem::Entry(av));
            }
            return true;
        }
        false
    }

    fn merge_entry_item(
        &mut self,
        item: &str,
        o: Option<&Entry>,
        a: Option<&Entry>,
        b: Option<&Entry>,
    ) -> bool {
        let ov = o.and_then(|e| self.preprocess(e.part(item)));
        let av = a.and_then(|e| self.preprocess(e.part(item)));
        let bv = b.and_then(|e| self.preprocess(e.part(item)));
        self.merge_block_vals(ov, av, bv)
    }

    fn merge_conflict_str(&mut self, a: Option<&[u8]>, b: Option<&[u8]>) {
        let mut items: Vec<Vec<u8>> = vec![b"<<<<<<<".to_vec()];
        if let Some(av) = a {
            items.push(av.to_vec());
        }
        items.push(b"=======".to_vec());
        if let Some(bv) = b {
            items.push(bv.to_vec());
        }
        items.push(b">>>>>>>".to_vec());
        self.exitcode = 1;
        for it in items.into_iter().rev() {
            self.result.insert(0, ResultItem::Text(it));
        }
    }

    fn merge_conflict_entries(&mut self, a: Option<&Entry>, b: Option<&Entry>) {
        let mut items: Vec<ResultItem> = vec![ResultItem::Text(b"<<<<<<<".to_vec())];
        if let Some(e) = a {
            items.push(ResultItem::Entry(e.output()));
        }
        items.push(ResultItem::Text(b"=======".to_vec()));
        if let Some(e) = b {
            items.push(ResultItem::Entry(e.output()));
        }
        items.push(ResultItem::Text(b">>>>>>>".to_vec()));
        self.exitcode = 1;
        for it in items.into_iter().rev() {
            self.result.insert(0, it);
        }
    }

    fn merge_conflict_lines(&mut self, a: &[Vec<u8>], b: &[Vec<u8>]) {
        let mut items: Vec<Vec<u8>> = vec![b"<<<<<<<".to_vec()];
        items.extend(a.iter().cloned());
        items.push(b"=======".to_vec());
        items.extend(b.iter().cloned());
        items.push(b">>>>>>>".to_vec());
        for it in items.into_iter().rev() {
            self.result.insert(0, ResultItem::Text(it));
        }
    }

    fn merge_conflict_part(&mut self, a: Option<&Entry>, b: Option<&Entry>, item: &str) {
        let get = |e: Option<&Entry>| -> Option<Vec<u8>> {
            e.and_then(|en| match en.part(item) {
                PartRef::Str(s) => s.map(|x| x.to_vec()),
                PartRef::Lines(l) => {
                    let mut v = Vec::new();
                    for (i, line) in l.iter().enumerate() {
                        if i > 0 {
                            v.push(b'\n');
                        }
                        v.extend_from_slice(line);
                    }
                    Some(v)
                }
            })
        };
        let av = get(a);
        let bv = get(b);
        self.merge_conflict_str(av.as_deref(), bv.as_deref());
    }

    fn merge_entries(&mut self, o: Option<&Entry>, a: &Entry, b: &Entry) {
        if !self.merge_entry_item("blank_after_trailer", o, Some(a), Some(b)) {
            self.result.insert(0, ResultItem::Text(Vec::new()));
        }
        if !self.merge_entry_item("trailer", o, Some(a), Some(b)) {
            self.merge_conflict_part(Some(a), Some(b), "trailer");
        }
        if !self.merge_entry_item("blank_after_changes", o, Some(a), Some(b)) {
            self.result.insert(0, ResultItem::Text(Vec::new()));
        }
        // Algorithm::Merge fallback: equal→@$a else conflict block, NO
        // exitcode (CONFLICT callback never invoked).
        let ca = &a.changes;
        let cb = &b.changes;
        let ca_join = ca.join(&b"\n"[..]);
        let cb_join = cb.join(&b"\n"[..]);
        if ca_join == cb_join {
            for l in ca.iter().rev() {
                self.result.insert(0, ResultItem::Text(l.clone()));
            }
        } else {
            self.merge_conflict_lines(ca, cb);
        }
        if !self.merge_entry_item("blank_after_header", o, Some(a), Some(b)) {
            self.result.insert(0, ResultItem::Text(Vec::new()));
        }
        if !self.merge_entry_item("header", o, Some(a), Some(b)) {
            self.merge_conflict_part(Some(a), Some(b), "header");
        }
    }

    fn compare_versions(&mut self, a: &Entry, b: &Entry) -> i32 {
        if self.merge_unreleased {
            let da = a.header_dists.as_ref().and_then(|d| d.first());
            let db = b.header_dists.as_ref().and_then(|d| d.first());
            let mut a_unrel = false;
            match da {
                Some(d) => a_unrel = d == "UNRELEASED",
                None => {
                    self.ctx.perl_warn(&perl_warn_prog_eq(&self.ctx.prog, 198));
                }
            }
            if a_unrel {
                let mut b_unrel = false;
                match db {
                    Some(d) => b_unrel = d == "UNRELEASED",
                    None => {
                        self.ctx.perl_warn(&perl_warn_prog_eq(&self.ctx.prog, 199));
                    }
                }
                if b_unrel {
                    return 0;
                }
            }
        }
        let mut av = a.header_version.clone();
        let mut bv = b.header_version.clone();
        if self.merge_prereleases {
            for (which, v) in [("av", &mut av), ("bv", &mut bv)] {
                match v {
                    Some(ver) => {
                        let s = ver.as_string();
                        let stripped = match s.rfind('~') {
                            Some(i) => s[..i].to_string(),
                            None => s,
                        };
                        *ver = Version::new(&stripped);
                    }
                    None => {
                        let line = if which == "av" { 207 } else { 208 };
                        self.ctx
                            .perl_warn(&perl_warn_subst(&self.ctx.prog, which, line));
                    }
                }
            }
        }
        // Dpkg::Version->new($av) — object→stringify→reparse; undef warns
        let avs = match &av {
            Some(v) => Version::new(&v.as_string()),
            None => {
                self.ctx.perl_warn(
                    b"Use of uninitialized value $ver in pattern match (m//) at /usr/share/perl5/Dpkg/Version.pm line 105.",
                );
                self.ctx.perl_warn(
                    b"Use of uninitialized value $ver in pattern match (m//) at /usr/share/perl5/Dpkg/Version.pm line 112.",
                );
                Version::new_undef()
            }
        };
        let bvs = match &bv {
            Some(v) => Version::new(&v.as_string()),
            None => {
                self.ctx.perl_warn(
                    b"Use of uninitialized value $ver in pattern match (m//) at /usr/share/perl5/Dpkg/Version.pm line 105.",
                );
                self.ctx.perl_warn(
                    b"Use of uninitialized value $ver in pattern match (m//) at /usr/share/perl5/Dpkg/Version.pm line 112.",
                );
                Version::new_undef()
            }
        };
        // _comparison: epoch → version → revision via version_compare_part;
        // undef version parts warn in version_split_digits (line 410).
        let r = compare_part(&avs.epoch, &bvs.epoch);
        if r != 0 {
            return r;
        }
        if avs.version_is_undef() {
            self.ctx.perl_warn(
                b"Use of uninitialized value $version in split at /usr/share/perl5/Dpkg/Version.pm line 410.",
            );
        }
        if bvs.version_is_undef() {
            self.ctx.perl_warn(
                b"Use of uninitialized value $version in split at /usr/share/perl5/Dpkg/Version.pm line 410.",
            );
        }
        let r = compare_part(
            avs.version.as_deref().unwrap_or(""),
            bvs.version.as_deref().unwrap_or(""),
        );
        if r != 0 {
            return r;
        }
        compare_part(&avs.revision, &bvs.revision)
    }
}

// ---------------------------------------------------------------------------
// Driver
// ---------------------------------------------------------------------------

fn usage(ctx: &Ctx) {
    let mut out = Vec::new();
    out.extend_from_slice(b"Usage: ");
    out.extend_from_slice(&ctx.progname);
    out.extend_from_slice(
        " [<option>...] <old> <new-a> <new-b> [<out>]\n\nOptions:\n  -m, --merge-prereleases  merge pre-releases together, ignores everything\n                             after the last '~' in the version.\n      --merge-unreleased   merge UNRELEASED entries together, ignoring their\n                             version numbers.\n  -?, --help               show this help message.\n      --version            show the version.\n".as_bytes(),
    );
    let _ = std::io::stdout().write_all(&out);
}

fn version(ctx: &Ctx) {
    let mut out = Vec::new();
    out.extend_from_slice(b"Debian ");
    out.extend_from_slice(&ctx.progname);
    out.extend_from_slice(b" version ");
    out.extend_from_slice(PROGVERSION.as_bytes());
    out.extend_from_slice(b".\n\nThis is free software; see the GNU General Public License version 2 or\nlater for copying conditions. There is NO warranty.\n");
    let _ = std::io::stdout().write_all(&out);
}

type OptsResult = Result<(bool, bool, Vec<Vec<u8>>), Vec<u8>>;

fn parse_options(ctx: &mut Ctx, args: &[Vec<u8>]) -> OptsResult {
    let mut merge_prereleases = false;
    let mut merge_unreleased = false;
    let mut i = 0usize;
    let mut positionals: Vec<Vec<u8>> = Vec::new();
    let mut no_more = false;
    while i < args.len() {
        let a = &args[i];
        if no_more {
            positionals.push(a.clone());
            i += 1;
            continue;
        }
        if a == b"--" {
            no_more = true;
            i += 1;
            continue;
        }
        if a == b"-" || !a.starts_with(b"-") {
            positionals.extend(args[i..].iter().cloned());
            break;
        }
        if a.starts_with(b"--") {
            let long = &a[2..];
            let (name, has_eq) = match long.iter().position(|&c| c == b'=') {
                Some(p) => (&long[..p], true),
                None => (long, false),
            };
            let report_name: &[u8] = if name.is_empty() { long } else { name };
            match name {
                b"help" | b"?" => {
                    if has_eq {
                        let mut e = b"Option ".to_vec();
                        e.extend_from_slice(report_name);
                        e.extend_from_slice(b" does not take an argument\n");
                        return Err(e);
                    }
                    usage(ctx);
                    std::process::exit(0);
                }
                b"version" => {
                    if has_eq {
                        let mut e = b"Option ".to_vec();
                        e.extend_from_slice(report_name);
                        e.extend_from_slice(b" does not take an argument\n");
                        return Err(e);
                    }
                    version(ctx);
                    std::process::exit(0);
                }
                b"merge-prereleases" | b"m" => {
                    if has_eq {
                        let mut e = b"Option ".to_vec();
                        e.extend_from_slice(report_name);
                        e.extend_from_slice(b" does not take an argument\n");
                        return Err(e);
                    }
                    merge_prereleases = true;
                }
                b"merge-unreleased" => {
                    if has_eq {
                        let mut e = b"Option ".to_vec();
                        e.extend_from_slice(report_name);
                        e.extend_from_slice(b" does not take an argument\n");
                        return Err(e);
                    }
                    merge_unreleased = true;
                }
                _ => {
                    let mut e = b"Unknown option: ".to_vec();
                    e.extend_from_slice(report_name);
                    e.push(b'\n');
                    return Err(e);
                }
            }
            i += 1;
            continue;
        }
        // single-dash bundle
        let body = &a[1..];
        if body.is_empty() {
            positionals.push(a.clone());
            i += 1;
            continue;
        }
        let c = body[0];
        let rest_empty = body.len() == 1;
        match c {
            b'm' => {
                if !rest_empty {
                    return Err(b"Option m does not take an argument\n".to_vec());
                }
                merge_prereleases = true;
            }
            b'?' => {
                if !rest_empty {
                    return Err(b"Option ? does not take an argument\n".to_vec());
                }
                usage(ctx);
                std::process::exit(0);
            }
            _ => {
                let mut e = b"Unknown option: ".to_vec();
                e.push(c);
                e.push(b'\n');
                return Err(e);
            }
        }
        i += 1;
    }
    Ok((merge_prereleases, merge_unreleased, positionals))
}

pub fn run(args: &[Vec<u8>], prog: &[u8]) -> i32 {
    let progname = prog.rsplit(|&c| c == b'/').next().unwrap_or(prog).to_vec();
    let dpkg_colors = std::env::var("DPKG_COLORS").unwrap_or_else(|_| "auto".into());
    let use_color = match dpkg_colors.as_str() {
        "auto" => std::io::stdout().is_terminal() || std::io::stderr().is_terminal(),
        "always" => true,
        _ => false,
    };
    let mut ctx = Ctx {
        progname,
        prog: prog.to_vec(),
        use_color,
        bang: 0,
        diag_emitted: false,
    };

    let (merge_prereleases, merge_unreleased, pos) = match parse_options(&mut ctx, args) {
        Ok(v) => v,
        Err(msg) => ctx.usageerr(&msg),
    };

    if pos.len() < 3 {
        ctx.usageerr(b"needs at least three arguments");
    }
    let old = pos[0].clone();
    let new_a = pos[1].clone();
    let new_b = pos[2].clone();
    let out_file = pos.get(3).cloned();

    let file_exists = |p: &[u8]| -> bool {
        let os = OsStr::from_bytes(p);
        std::fs::metadata(os).is_ok()
    };
    if !(file_exists(&old) && file_exists(&new_a) && file_exists(&new_b)) {
        ctx.usageerr(b"file arguments need to exist");
    }

    let is_stdin = |p: &[u8]| p == b"-";
    let lo = decompress_file(&mut ctx, &old, is_stdin(&old));
    let la = decompress_file(&mut ctx, &new_a, is_stdin(&new_a));
    let lb = decompress_file(&mut ctx, &new_b, is_stdin(&new_b));
    let cho = lo.changelog;
    let cha = la.changelog;
    let chb = lb.changelog;

    let mut o: VecDeque<Option<Entry>> = cho.entries.iter().rev().cloned().map(Some).collect();
    let mut a: VecDeque<Option<Entry>> = cha.entries.iter().rev().cloned().map(Some).collect();
    let mut b: VecDeque<Option<Entry>> = chb.entries.iter().rev().cloned().map(Some).collect();

    let mut m = Merger {
        ctx: &mut ctx,
        exitcode: 0,
        result: Vec::new(),
        merge_prereleases,
        merge_unreleased,
    };

    // tail merge — preprocess merge_tail chomps ONE trailing \n
    let tail_of = |c: &Changelog| -> Option<Vec<u8>> {
        c.unparsed_tail.as_ref().map(|t| {
            let mut s = t.clone();
            if s.last() == Some(&b'\n') {
                s.pop();
            }
            s
        })
    };
    let to = tail_of(&cho);
    let ta = tail_of(&cha);
    let tb = tail_of(&chb);
    if !m.merge_block_vals(to, ta.clone(), tb.clone()) {
        // merge_conflict uses UNCHOMPED tails
        m.merge_conflict_str(cha.unparsed_tail.as_deref(), chb.unparsed_tail.as_deref());
    }

    loop {
        let item_o = o.pop_front().unwrap_or(None);
        let item_a = a.pop_front().unwrap_or(None);
        let item_b = b.pop_front().unwrap_or(None);
        let mut items: [Option<Entry>; 3] = [item_o, item_a, item_b];
        let arrays: [&mut VecDeque<Option<Entry>>; 3] = [&mut o, &mut a, &mut b];
        let mut minitem: Option<usize> = None;
        for i in 0..3 {
            if minitem.is_some() && items[i].is_some() {
                let cmp = {
                    let mi = items[minitem.unwrap()].as_ref().unwrap();
                    let ci = items[i].as_ref().unwrap();
                    m.compare_versions(mi, ci)
                };
                if cmp > 0 {
                    minitem = Some(i);
                    for j in 0..i {
                        arrays[j].push_front(items[j].take());
                    }
                } else if cmp < 0 {
                    arrays[i].push_front(items[i].take());
                }
            } else if items[i].is_some() {
                minitem = Some(i);
            }
        }
        let (e_o, e_a, e_b) = (items[0].as_ref(), items[1].as_ref(), items[2].as_ref());
        if e_o.is_none() && e_a.is_none() && e_b.is_none() {
            break;
        }
        if !m.merge_block_entries(e_o, e_a, e_b) {
            if e_a.is_some() && e_b.is_some() {
                m.merge_entries(e_o, items[1].as_ref().unwrap(), items[2].as_ref().unwrap());
            } else {
                m.merge_conflict_entries(e_a, e_b);
            }
        }
    }

    let mut render: Vec<u8> = Vec::new();
    for item in &m.result {
        match item {
            ResultItem::Text(t) => {
                render.extend_from_slice(t);
                render.push(b'\n');
            }
            ResultItem::Entry(e) => render.extend_from_slice(e),
        }
    }

    if let Some(of) = out_file {
        if of != b"-" {
            match std::fs::write(OsStr::from_bytes(&of), &render) {
                Ok(()) => {}
                Err(e) => {
                    let errno = e.raw_os_error().unwrap_or(0);
                    ctx.bang = errno;
                    let mut msg = Vec::new();
                    msg.extend_from_slice(b"cannot write ");
                    msg.extend_from_slice(&of);
                    ctx.syserr(&msg, errno);
                }
            }
        } else {
            let _ = std::io::stdout().write_all(&render);
            let _ = std::io::stdout().flush();
        }
    } else {
        let _ = std::io::stdout().write_all(&render);
        let _ = std::io::stdout().flush();
    }
    m.exitcode
}
