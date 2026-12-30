//! Pure filter, sums, coverage and details logic for one scan generation.
//!
//! The module performs no disk I/O and does not depend on any UI crate.

use crate::scan::{CoverageIssue, ScanId, ScanPhase};
use crate::tree::{NodeId, Tree};
use std::path::{Path, PathBuf};

const MIN_BYTES_ERROR: &str = "The smallest size must be a whole number, e.g. 500 MiB or 2 GB";

fn parse_minimum(text: &str) -> Option<u64> {
    let end = text.bytes().take_while(u8::is_ascii_digit).count();
    let n = text[..end].parse::<u64>().ok()?;
    let scale = match text[end..].trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "kb" => 1000,
        "mb" => 1_000_000,
        "gb" => 1_000_000_000,
        "tb" => 1_000_000_000_000,
        "kib" => 1 << 10,
        "mib" => 1 << 20,
        "gib" => 1 << 30,
        "tib" => 1 << 40,
        _ => return None,
    };
    n.checked_mul(scale)
}

/// Raw text fields of the filter editor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilterDraft {
    pub name: String,
    pub extension: String,
    pub min_bytes: String,
    /// See [`Filter::age`].
    pub age: i32,
}

/// Parsed filter criteria.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    pub name: Option<String>,
    pub extension: Option<String>,
    pub min_bytes: Option<u64>,
    pub max_bytes: Option<u64>,
    /// Days since the last change: at most this many when positive, at least
    /// this many when negative, any when zero.
    pub age: i32,
}

impl Filter {
    /// Parses the draft. Trims fields; empty means not set. `extension` strips leading dots
    /// ("zip", ".zip" -> Some("zip")); comparison is case-insensitive. the size field accepts a minimum,
    /// inclusive lower..upper bounds or =exact, with optional SI or IEC units.
    pub fn from_draft(draft: &FilterDraft) -> Result<Self, String> {
        let name = trimmed(&draft.name).map(str::to_string);
        let extension = trimmed(&draft.extension)
            .map(|text| text.trim_start_matches('.'))
            .filter(|text| text.chars().any(|c| !matches!(c, '.' | ',' | ';' | ' ')))
            .map(str::to_string);
        if extension.as_ref().is_some_and(|s| {
            s.split([',', ';', ' ']).any(|part| {
                part.trim_start_matches('.')
                    .strip_prefix('!')
                    .is_some_and(|ext| ext.trim_matches('.').is_empty())
            })
        }) {
            return Err(tr!("Enter an extension after !, e.g. !tmp").into());
        }
        let parse = |s: &str| {
            parse_minimum(s.trim()).ok_or_else(|| crate::lang::get(MIN_BYTES_ERROR).to_string())
        };
        let (min_bytes, max_bytes) = match trimmed(&draft.min_bytes) {
            None => (None, None),
            Some(text) if text.starts_with('=') => {
                let n = parse(&text[1..])?;
                (Some(n), Some(n))
            }
            Some(text) if text.contains("..") => {
                let (lo, hi) = text.split_once("..").unwrap();
                let lo = trimmed(lo).map(parse).transpose()?;
                let hi = trimmed(hi).map(parse).transpose()?;
                if lo.is_none() && hi.is_none() {
                    return Err(tr!("Enter a size limit, e.g. ..10 MiB").into());
                }
                if lo.zip(hi).is_some_and(|(a, b)| a > b) {
                    return Err(tr!("The lower size limit is above the upper one").into());
                }
                (lo, hi)
            }
            Some(text) => (Some(parse(text)?), None),
        };
        Ok(Self {
            name,
            extension,
            min_bytes,
            max_bytes,
            age: draft.age,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.extension.is_none()
            && self.min_bytes.is_none()
            && self.max_bytes.is_none()
            && self.age == 0
    }

    /// Name criterion: case-insensitive substring of `name`. Extension criterion: applies only
    /// to files (`!is_dir`), case-insensitive equality with the text after the last '.' in the
    /// name. Positive criteria are OR-ed. Excluded suffixes veto file matches.
    #[allow(dead_code)] // Part of the filter API used by tests and callers outside the app.
    pub fn matches_text(&self, name: &str, is_dir: bool) -> bool {
        if self.name.is_none() && self.extension.is_none() {
            return true;
        }
        let mut scratch = String::new();
        TextCriteria::new(self).matches(name, is_dir, &mut scratch)
    }

    /// Evaluation over the entries of the current scope (deterministic, input order preserved).
    pub fn evaluate(
        &self,
        generation: ScanId,
        data_revision: u64,
        filter_revision: u64,
        entries: &[FilterEntry],
    ) -> FilterView {
        self.evaluate_iter(
            generation,
            data_revision,
            filter_revision,
            entries.iter().cloned(),
        )
    }
    #[cfg(test)]
    pub fn evaluate_tree(
        &self,
        generation: ScanId,
        data_revision: u64,
        filter_revision: u64,
        tree: &Tree,
        folder: NodeId,
    ) -> FilterView {
        let mut builder = ViewBuilder::new(self);
        for id in tree.children(folder) {
            builder.add(tree, id);
        }
        builder.finish(generation, data_revision, filter_revision)
    }
    fn evaluate_iter(
        &self,
        generation: ScanId,
        data_revision: u64,
        filter_revision: u64,
        entries: impl Iterator<Item = FilterEntry>,
    ) -> FilterView {
        let mut builder = ViewBuilder::new(self);
        for entry in entries {
            if !builder.begin_entry(entry.bytes) {
                continue;
            }
            builder.consider(entry.id, &entry.name, entry.is_dir, entry.bytes);
        }
        builder.finish(generation, data_revision, filter_revision)
    }
}

fn trimmed(text: &str) -> Option<&str> {
    let text = text.trim();
    if text.is_empty() { None } else { Some(text) }
}

/// Prepared text criterion: ASCII criteria are kept as-is (compared case-insensitively on
/// bytes); non-ASCII criteria are lowercased once up front.
enum Criterion<'a> {
    Ascii(&'a str),
    Lowered(String),
}

impl<'a> Criterion<'a> {
    fn new(criterion: &'a str) -> Self {
        if criterion.is_ascii() {
            Self::Ascii(criterion)
        } else {
            Self::Lowered(criterion.to_lowercase())
        }
    }

    /// Equivalent to `name.to_lowercase().contains(&criterion.to_lowercase())`.
    /// Reuses `scratch` for the lowercased name to avoid an allocation per entry.
    fn matches_name(&self, name: &str, scratch: &mut String) -> bool {
        match self {
            Self::Ascii(criterion) => {
                if name.is_ascii() {
                    contains_ignore_ascii_case(name, criterion)
                } else {
                    lowercase_into(name, scratch);
                    contains_ignore_ascii_case(scratch, criterion)
                }
            }
            Self::Lowered(criterion_lower) => {
                if name.is_ascii() && criterion_lower.is_ascii() {
                    contains_ignore_ascii_case(name, criterion_lower)
                } else {
                    lowercase_into(name, scratch);
                    scratch.contains(criterion_lower.as_str())
                }
            }
        }
    }

    /// Equivalent to `extension.to_lowercase() == criterion.to_lowercase()`.
    /// Reuses `scratch` for the lowercased extension to avoid an allocation per entry.
    fn matches_extension(&self, extension: &str, scratch: &mut String) -> bool {
        match self {
            Self::Ascii(criterion) => {
                if extension.is_ascii() {
                    extension.eq_ignore_ascii_case(criterion)
                } else {
                    lowercase_into(extension, scratch);
                    scratch.eq_ignore_ascii_case(criterion)
                }
            }
            Self::Lowered(criterion_lower) => {
                if extension.is_ascii() && criterion_lower.is_ascii() {
                    extension.eq_ignore_ascii_case(criterion_lower)
                } else {
                    lowercase_into(extension, scratch);
                    scratch == criterion_lower
                }
            }
        }
    }

    /// Fast path for an all-ASCII name: `matches_name` on the decoded string would see
    /// the same ASCII text, so matching directly on UTF-16 units is equivalent.
    fn matches_name_ascii(&self, name: &[u16]) -> bool {
        match self {
            Self::Ascii(criterion) => contains_ignore_ascii_case_units(name, criterion.as_bytes()),
            Self::Lowered(criterion_lower) => {
                // An ASCII name lowercases to ASCII; a non-ASCII lowered criterion cannot
                // occur in it.
                criterion_lower.is_ascii()
                    && contains_ignore_ascii_case_units(name, criterion_lower.as_bytes())
            }
        }
    }

    /// Fast path for an all-ASCII extension; mirrors `matches_extension` on ASCII text.
    fn matches_extension_ascii(&self, extension: &[u16]) -> bool {
        match self {
            Self::Ascii(criterion) => eq_ignore_ascii_case_units(extension, criterion.as_bytes()),
            Self::Lowered(criterion_lower) => {
                criterion_lower.is_ascii()
                    && eq_ignore_ascii_case_units(extension, criterion_lower.as_bytes())
            }
        }
    }
}

/// Lowercases `from` into `scratch`, equivalent to `from.to_lowercase()`.
///
/// `str::to_lowercase` applies the contextual Greek final-sigma rule (Σ -> ς at word end).
/// Strings containing Σ take the std path; all others are mapped character by character.
fn lowercase_into(from: &str, scratch: &mut String) {
    scratch.clear();
    for ch in from.chars() {
        if ch == '\u{03A3}' {
            scratch.clear();
            scratch.push_str(&from.to_lowercase());
            return;
        }
        scratch.extend(ch.to_lowercase());
    }
}

/// Decodes UTF-16 units into `scratch` exactly like `String::from_utf16_lossy`
/// (unpaired surrogates become U+FFFD), reusing the buffer's capacity.
fn write_lossy_utf16(units: &[u16], scratch: &mut String) {
    scratch.clear();
    scratch.extend(
        char::decode_utf16(units.iter().copied()).map(|result| result.unwrap_or('\u{FFFD}')),
    );
}

/// Bounds of the modification time in Unix seconds.
#[derive(Clone, Copy)]
struct Dates {
    from: u32,
    to: u32,
}

impl Dates {
    fn new(age: i32) -> Option<Self> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as u32);
        let limit = now.saturating_sub(age.unsigned_abs().saturating_mul(86_400));
        match age {
            0 => None,
            1.. => Some(Self {
                from: limit.max(1),
                to: u32::MAX,
            }),
            _ => Some(Self { from: 1, to: limit }),
        }
    }

    /// Unknown times are stored as zero and never fit.
    fn contains(self, time: u32) -> bool {
        (self.from..=self.to).contains(&time)
    }
}

/// Last change of a file, or the newest one below a folder.
fn changed(tree: &Tree, id: NodeId) -> u32 {
    if tree.is_dir(id) {
        tree.dir_stats(id).map_or(0, |stats| stats.newest)
    } else {
        tree.modified(id).unwrap_or(0)
    }
}

/// Accumulates the filter view in one pass over the scope entries.
pub(crate) struct ViewBuilder<'a> {
    /// Whether names matter, so that they need to be read at all.
    decode: bool,
    decoded: String,
    criteria: TextCriteria<'a>,
    min_bytes: Option<u64>,
    max_bytes: Option<u64>,
    dates: Option<Dates>,
    matched: Vec<FilterMatch>,
    unresolved: Vec<NodeId>,
    matched_known_bytes: Option<u64>,
    base_known_bytes: Option<u64>,
    known_entries: usize,
    unknown_entries: usize,
    lower_scratch: String,
}

const INITIAL_MATCHED_CAPACITY: usize = 256;

impl<'a> ViewBuilder<'a> {
    pub(crate) fn new(filter: &'a Filter) -> Self {
        Self {
            decode: filter.name.is_some() || filter.extension.is_some(),
            decoded: String::new(),
            criteria: TextCriteria::new(filter),
            min_bytes: filter.min_bytes,
            max_bytes: filter.max_bytes,
            dates: Dates::new(filter.age),
            matched: Vec::with_capacity(INITIAL_MATCHED_CAPACITY),
            unresolved: Vec::new(),
            matched_known_bytes: Some(0),
            base_known_bytes: Some(0),
            known_entries: 0,
            unknown_entries: 0,
            lower_scratch: String::new(),
        }
    }

    /// Takes the next child of the folder into account.
    pub(crate) fn add(&mut self, tree: &Tree, id: NodeId) {
        let is_dir = tree.is_dir(id);
        let bytes = if is_dir {
            tree.total(id).known_bytes
        } else {
            tree.file_bytes(id)
        };
        if !self.begin_entry(bytes)
            || self
                .dates
                .is_some_and(|dates| !dates.contains(changed(tree, id)))
        {
            return;
        }
        if !self.decode {
            return self.consider(id, "", is_dir, bytes);
        }
        let name = tree.name(id);
        if name.iter().all(|&unit| unit < 0x80) {
            self.consider_ascii(id, name, is_dir, bytes);
        } else {
            let mut decoded = std::mem::take(&mut self.decoded);
            write_lossy_utf16(name, &mut decoded);
            self.consider(id, &decoded, is_dir, bytes);
            self.decoded = decoded;
        }
    }

    /// Counts the entry in the scope totals. Returns false when the entry is known to fail
    /// `min_bytes`, so its name does not need to be decoded or matched.
    fn begin_entry(&mut self, bytes: Option<u64>) -> bool {
        if let Some(n) = bytes {
            self.known_entries += 1;
            self.base_known_bytes = self.base_known_bytes.and_then(|b| b.checked_add(n));
            if self.min_bytes.is_some_and(|min| n < min)
                || self.max_bytes.is_some_and(|max| n > max)
            {
                return false;
            }
        } else {
            self.unknown_entries += 1;
        }
        true
    }

    fn consider(&mut self, id: NodeId, name: &str, is_dir: bool, bytes: Option<u64>) {
        if !self.criteria.matches(name, is_dir, &mut self.lower_scratch) {
            return;
        }
        self.record(id, bytes);
    }

    /// Fast path for an all-ASCII UTF-16 name, matched without decoding to `String`.
    fn consider_ascii(&mut self, id: NodeId, name: &[u16], is_dir: bool, bytes: Option<u64>) {
        if !self.criteria.matches_ascii_units(name, is_dir) {
            return;
        }
        self.record(id, bytes);
    }

    fn record(&mut self, id: NodeId, bytes: Option<u64>) {
        // Known sizes have already passed both bounds in begin_entry.
        if bytes.is_none() && (self.min_bytes.is_some() || self.max_bytes.is_some()) {
            self.unresolved.push(id);
            return;
        }
        self.matched.push(FilterMatch { id, bytes });
        if let Some(n) = bytes {
            self.matched_known_bytes = self.matched_known_bytes.and_then(|b| b.checked_add(n));
        }
    }

    pub(crate) fn finish(
        self,
        generation: ScanId,
        data_revision: u64,
        filter_revision: u64,
    ) -> FilterView {
        let overflow = self.matched_known_bytes.is_none() || self.base_known_bytes.is_none();
        FilterView {
            generation,
            data_revision,
            filter_revision,
            matched: self.matched,
            unresolved: self.unresolved,
            matched_known_bytes: self.matched_known_bytes,
            base_known_bytes: self.base_known_bytes,
            overflow,
            known_entries: self.known_entries,
            unknown_entries: self.unknown_entries,
            total_entries: self.known_entries + self.unknown_entries,
        }
    }
}

// Wildcards match an entire filename. Only the latest star needs a retry
// cursor. Both the UTF-16 ASCII iterator and str::Chars are cheap to clone.
fn glob_matches(pattern: &[char], mut input: impl Iterator<Item = char> + Clone) -> bool {
    let mut at = 0;
    let mut retry = None;
    loop {
        if pattern.get(at) == Some(&'*') {
            at += 1;
            if at == pattern.len() {
                return true;
            }
            retry = Some((at, input.clone()));
            continue;
        }
        let Some(ch) = input.next() else {
            return at == pattern.len();
        };
        if pattern.get(at).is_some_and(|&p| p == '?' || p == ch) {
            at += 1;
        } else if let Some((after_star, saved)) = &mut retry {
            if saved.next().is_none() {
                return false;
            }
            at = *after_star;
            input = saved.clone();
        } else {
            return false;
        }
    }
}

/// Text criteria of a filter, prepared once per `evaluate` / `matches_text` call.
struct TextCriteria<'a> {
    name: Option<Criterion<'a>>,
    glob: Option<Vec<char>>,
    extension: Vec<Criterion<'a>>,
    excluded: Vec<Criterion<'a>>,
}

impl<'a> TextCriteria<'a> {
    fn new(filter: &'a Filter) -> Self {
        Self {
            name: filter.name.as_deref().map(Criterion::new),
            glob: filter
                .name
                .as_deref()
                .filter(|s| s.contains(['*', '?']))
                .map(|s| s.to_lowercase().chars().collect()),
            extension: filter
                .extension
                .iter()
                .flat_map(|s| s.split([',', ';', ' ']))
                .map(|s| s.trim().trim_start_matches('.'))
                .filter(|s| !s.is_empty() && !s.starts_with('!'))
                .map(Criterion::new)
                .collect(),
            excluded: filter
                .extension
                .iter()
                .flat_map(|s| s.split([',', ';', ' ']))
                .filter_map(|s| s.trim().trim_start_matches('.').strip_prefix('!'))
                .map(|s| s.trim_start_matches('.'))
                .filter(|s| !s.is_empty())
                .map(Criterion::new)
                .collect(),
        }
    }

    fn matches(&self, name: &str, is_dir: bool, scratch: &mut String) -> bool {
        if !is_dir
            && !self.excluded.is_empty()
            && file_extension(name).is_some_and(|ext| {
                self.excluded
                    .iter()
                    .any(|c| c.matches_extension(ext, scratch))
            })
        {
            return false;
        }
        if self.name.is_none() && self.extension.is_empty() {
            return true;
        }
        let name_matches = if let Some(glob) = &self.glob {
            lowercase_into(name, scratch);
            glob_matches(glob, scratch.chars())
        } else {
            self.name
                .as_ref()
                .is_some_and(|criterion| criterion.matches_name(name, scratch))
        };
        let extension_matches = !is_dir
            && !self.extension.is_empty()
            && file_extension(name).is_some_and(|ext| {
                self.extension
                    .iter()
                    .any(|c| c.matches_extension(ext, scratch))
            });
        name_matches || extension_matches
    }

    /// ASCII fast path for `matches`: caller guarantees every unit of `name` is `< 0x80`,
    /// so lossy UTF-16 decoding would yield the same ASCII text without replacement
    /// characters or multi-unit mappings. Equivalent to `matches` on that decoded name,
    /// without decoding or allocating a scratch string.
    fn matches_ascii_units(&self, name: &[u16], is_dir: bool) -> bool {
        debug_assert!(name.iter().all(|&unit| unit < 0x80));
        if !is_dir
            && !self.excluded.is_empty()
            && file_extension_ascii(name)
                .is_some_and(|ext| self.excluded.iter().any(|c| c.matches_extension_ascii(ext)))
        {
            return false;
        }
        if self.name.is_none() && self.extension.is_empty() {
            return true;
        }
        let name_matches = if let Some(glob) = &self.glob {
            glob_matches(
                glob,
                name.iter()
                    .map(|&u| char::from((u as u8).to_ascii_lowercase())),
            )
        } else {
            self.name
                .as_ref()
                .is_some_and(|criterion| criterion.matches_name_ascii(name))
        };
        let extension_matches = !is_dir
            && !self.extension.is_empty()
            && file_extension_ascii(name).is_some_and(|ext| {
                self.extension
                    .iter()
                    .any(|c| c.matches_extension_ascii(ext))
            });
        name_matches || extension_matches
    }
}

#[cfg(feature = "gui")]
pub(crate) struct FileMatcher<'a> {
    criteria: TextCriteria<'a>,
    minimum: u64,
    maximum: u64,
    dates: Option<Dates>,
    recent: [Option<(u64, bool)>; 32],
    decoded: String,
    lower: String,
}
#[cfg(feature = "gui")]
impl<'a> FileMatcher<'a> {
    pub fn new(filter: &'a Filter) -> Self {
        Self {
            criteria: TextCriteria::new(filter),
            minimum: filter.min_bytes.unwrap_or_default(),
            maximum: filter.max_bytes.unwrap_or(u64::MAX),
            dates: Dates::new(filter.age),
            recent: [None; 32],
            decoded: String::new(),
            lower: String::new(),
        }
    }
    pub fn accepts(&mut self, units: &[u16], bytes: u64, modified: u32) -> bool {
        if bytes < self.minimum
            || bytes > self.maximum
            || self.dates.is_some_and(|dates| !dates.contains(modified))
        {
            return false;
        }
        if self.criteria.name.is_none() {
            if self.criteria.extension.is_empty() && self.criteria.excluded.is_empty() {
                return true;
            }
            // Only inspect the suffix. Non-ASCII basenames need no decoding.
            let Some(ext) = file_extension_ascii(units) else {
                return self.criteria.extension.is_empty();
            };
            if ext.len() <= 7 && ext.iter().all(|&u| u < 128) {
                let mut key = 0u64;
                for &u in ext {
                    key = (key << 8) | u64::from((u as u8).to_ascii_lowercase());
                }
                key |= (ext.len() as u64) << 56;
                let slot = (key.wrapping_mul(0x9e3779b97f4a7c15) >> 59) as usize;
                if let Some((old, result)) = self.recent[slot]
                    && old == key
                {
                    return result;
                }
                let result = (self.criteria.extension.is_empty()
                    || self
                        .criteria
                        .extension
                        .iter()
                        .any(|c| c.matches_extension_ascii(ext)))
                    && !self
                        .criteria
                        .excluded
                        .iter()
                        .any(|c| c.matches_extension_ascii(ext));
                self.recent[slot] = Some((key, result));
                return result;
            }
        }
        if units.iter().all(|&u| u < 128) {
            return self.criteria.matches_ascii_units(units, false);
        }
        write_lossy_utf16(units, &mut self.decoded);
        self.criteria.matches(&self.decoded, false, &mut self.lower)
    }
}

/// ASCII lowercase folding for one UTF-16 unit: only `A-Z` change.
fn ascii_lower_u16(unit: u16) -> u16 {
    if (u16::from(b'A')..=u16::from(b'Z')).contains(&unit) {
        unit + 0x20
    } else {
        unit
    }
}

/// ASCII case-insensitive equality between UTF-16 units and ASCII bytes.
fn eq_ignore_ascii_case_units(units: &[u16], needle: &[u8]) -> bool {
    units.len() == needle.len()
        && units
            .iter()
            .zip(needle)
            .all(|(&unit, &byte)| ascii_lower_u16(unit) == ascii_lower_u16(u16::from(byte)))
}

/// ASCII case-insensitive substring search on UTF-16 units (needle is ASCII bytes).
fn contains_ignore_ascii_case_units(haystack: &[u16], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > haystack.len() {
        return false;
    }
    let first = ascii_lower_u16(u16::from(needle[0]));
    let last_start = haystack.len() - needle.len();
    (0..=last_start).any(|start| {
        ascii_lower_u16(haystack[start]) == first
            && eq_ignore_ascii_case_units(&haystack[start..start + needle.len()], needle)
    })
}

fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let haystack = haystack.as_bytes();
    let needle = needle.as_bytes();
    if needle.is_empty() {
        return true;
    }
    if needle.len() > haystack.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

fn file_extension(name: &str) -> Option<&str> {
    let (prefix, extension) = name.rsplit_once('.')?;
    if prefix.is_empty() || extension.is_empty() {
        None
    } else {
        Some(extension)
    }
}

/// ASCII fast-path counterpart of `file_extension` over UTF-16 units: the suffix after
/// the last `.`, unless there is no `.`, the prefix is empty or the suffix is empty.
fn file_extension_ascii(name: &[u16]) -> Option<&[u16]> {
    let dot = name.iter().rposition(|&unit| unit == u16::from(b'.'))?;
    let prefix = &name[..dot];
    let extension = &name[dot + 1..];
    if prefix.is_empty() || extension.is_empty() {
        None
    } else {
        Some(extension)
    }
}

/// One entry of the current filter scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterEntry {
    pub id: NodeId,
    pub name: String,
    pub is_dir: bool,
    /// `None` = unknown size (never zero); for directories the aggregate known bytes.
    pub bytes: Option<u64>,
}

/// One matched entry; `bytes` is `None` only when matched as unknown (no threshold).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterMatch {
    pub id: NodeId,
    pub bytes: Option<u64>,
}

/// Shared result of evaluating a filter over the current scope, used by list and map.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterView {
    pub generation: ScanId,
    pub data_revision: u64,
    pub filter_revision: u64,
    /// Known entries passing text criteria and the threshold; unknown entries appear here only
    /// when both size bounds are absent. Input order.
    pub matched: Vec<FilterMatch>,
    /// Unknown-size entries passing text criteria with a size constraint: bounds cannot be
    /// decided.
    pub unresolved: Vec<NodeId>,
    /// Sum of known bytes of `matched`; None when overflowed u64.
    pub matched_known_bytes: Option<u64>,
    /// Sum of known bytes of all entries in scope; None when overflowed u64.
    pub base_known_bytes: Option<u64>,
    /// True when either sum overflowed u64.
    pub overflow: bool,
    pub known_entries: usize,
    pub unknown_entries: usize,
    pub total_entries: usize,
}

impl FilterView {
    pub fn share_denominator(&self) -> Option<u64> {
        self.matched_known_bytes
            .filter(|denominator| *denominator > 0)
    }
}

/// Coverage of the source for the current filter view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Coverage {
    pub generation: ScanId,
    /// Inherited from the scan; the filter never changes it.
    pub status: ScanPhase,
    /// Root failure reason when applicable.
    pub reason: Option<String>,
    /// Inherited scan gaps.
    pub issues: Vec<CoverageIssue>,
    /// In the current filter view scope (matched known).
    pub known_entries: usize,
    /// Unresolved plus matched unknown.
    pub unknown_entries: usize,
    /// `Complete && issues.is_empty() && unknown_entries == 0`.
    pub full: bool,
}

impl Coverage {
    pub fn from_view(
        view: &FilterView,
        status: ScanPhase,
        reason: Option<String>,
        issues: &[CoverageIssue],
    ) -> Self {
        let mut known_entries = 0usize;
        let mut matched_unknown = 0usize;
        for entry in &view.matched {
            if entry.bytes.is_some() {
                known_entries += 1;
            } else {
                matched_unknown += 1;
            }
        }
        let unknown_entries = view.unresolved.len() + matched_unknown;
        let full = status == ScanPhase::Complete && issues.is_empty() && unknown_entries == 0;
        Self {
            generation: view.generation,
            status,
            reason,
            issues: issues.to_vec(),
            known_entries,
            unknown_entries,
            full,
        }
    }

    pub fn issue_count(&self) -> usize {
        self.issues.len()
    }
}

/// Display state of an entry size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SizeState {
    Known(u64),
    Unknown,
    Overflow,
}

/// Share of a known size in a positive denominator.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Share {
    pub numerator: u64,
    pub denominator: u64,
}

impl Share {
    #[allow(dead_code)]
    pub fn fraction(self) -> f64 {
        self.numerator as f64 / self.denominator as f64
    }

    #[allow(dead_code)]
    pub fn percent(self) -> f64 {
        self.fraction() * 100.0
    }
}

/// What a details row describes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetailsSubject {
    Node(NodeId),
    Issue(usize),
}

/// Projection of one node or coverage issue without any disk query.
#[derive(Clone, Debug, PartialEq)]
pub struct Details {
    pub subject: DetailsSubject,
    pub name: String,
    /// Lossless identity.
    pub path: PathBuf,
    pub is_dir: bool,
    pub size: SizeState,
    pub reason: Option<String>,
    /// Only `Known` size with denominator `Some(d)` and `d > 0`.
    pub share: Option<Share>,
}

impl Details {
    pub fn display_path(&self) -> String {
        self.path.display().to_string()
    }
}

/// Details for a node; no I/O. `denominator` is the share denominator (e.g.
/// `matched_known_bytes`).
pub fn node_details(tree: &Tree, root: &Path, id: NodeId, denominator: Option<u64>) -> Details {
    let name = String::from_utf16_lossy(tree.name(id));
    let path = tree.path(id, root);
    let is_dir = tree.is_dir(id);
    let (size, reason) = if is_dir {
        let total = tree.total(id);
        match total.known_bytes {
            None => (
                SizeState::Overflow,
                Some(tr!("size out of range").to_string()),
            ),
            Some(bytes) if total.incomplete && bytes == 0 => (
                SizeState::Unknown,
                Some(tr!("no known size data").to_string()),
            ),
            Some(bytes) => (SizeState::Known(bytes), None),
        }
    } else {
        match tree.file_bytes(id) {
            Some(bytes) => (SizeState::Known(bytes), None),
            None => (SizeState::Unknown, Some(tr!("size unknown").to_string())),
        }
    };
    let share = match (size, denominator) {
        (SizeState::Known(numerator), Some(denominator)) if denominator > 0 => Some(Share {
            numerator,
            denominator,
        }),
        _ => None,
    };
    Details {
        subject: DetailsSubject::Node(id),
        name,
        path,
        is_dir,
        size,
        reason,
        share,
    }
}

/// Details for a coverage issue row (`index` is its position in the issues list).
pub fn issue_details(tree: &Tree, root: &Path, index: usize, issue: &CoverageIssue) -> Details {
    let label = issue.kind.label();
    let reason = match issue.os_code {
        Some(code) => tr!("{0} (code {1})", label, code),
        None => label.to_string(),
    };
    Details {
        subject: DetailsSubject::Issue(index),
        name: String::from_utf16_lossy(tree.name(issue.node)),
        path: tree.path(issue.node, root),
        is_dir: true,
        size: SizeState::Unknown,
        reason: Some(reason),
        share: None,
    }
}

/// Snapshot of the active folder's children as filter entries (name lossy-display, is_dir,
/// bytes: file -> `tree.file_bytes(id)` (None = unknown); dir -> `tree.total(id).known_bytes`).
#[cfg(test)]
fn entries_from_tree(tree: &Tree, folder: NodeId) -> Vec<FilterEntry> {
    tree.children(folder)
        .map(|id| {
            let is_dir = tree.is_dir(id);
            let bytes = if is_dir {
                tree.total(id).known_bytes
            } else {
                tree.file_bytes(id)
            };
            FilterEntry {
                id,
                name: String::from_utf16_lossy(tree.name(id)),
                is_dir,
                bytes,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::IssueKind;

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn root_path() -> PathBuf {
        PathBuf::from(r"C:\scan")
    }

    #[test]
    fn dates_limit_files_and_the_newest_file_of_a_folder() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as u32;
        let mut tree = Tree::new();
        let root = tree.root();
        let file = |tree: &mut Tree, parent, name: &str, age_days: u32| {
            let meta = crate::tree::FileMeta {
                modified: if age_days == u32::MAX {
                    0
                } else {
                    now - age_days * 86_400
                },
                ..Default::default()
            };
            tree.add_file_with(parent, &wide(name), Some(1), meta)
        };
        let fresh = file(&mut tree, root, "fresh", 2);
        let old = file(&mut tree, root, "old", 800);
        file(&mut tree, root, "unknown", u32::MAX);
        let mixed = tree.add_dir(root, &wide("mixed"));
        file(&mut tree, mixed, "new", 1);
        file(&mut tree, mixed, "ancient", 5000);
        let empty = tree.add_dir(root, &wide("empty"));
        for id in [mixed, empty, root] {
            tree.seal_dir(id);
        }
        tree.finalize();
        let found = |age| {
            let filter = Filter {
                age,
                ..Default::default()
            };
            assert_eq!(filter.is_empty(), age == 0);
            let mut view = ViewBuilder::new(&filter);
            tree.children(root).for_each(|id| view.add(&tree, id));
            let view = view.finish(ScanId::next(), 0, 0);
            view.matched.iter().map(|m| m.id).collect::<Vec<_>>()
        };
        assert_eq!(found(7), [fresh, mixed]);
        assert_eq!(found(-365), [old]);
        assert_eq!(found(0).len(), 5);
        assert_eq!(found(i32::MIN), []);
    }

    #[test]
    fn empty_filter_matches_every_entry_and_shares_one_view() {
        let mut tree = Tree::new();
        let root = tree.root();
        let a = tree.add_file(root, &wide("a.txt"), Some(100));
        let b = tree.add_file(root, &wide("b.txt"), Some(300));
        let c = tree.add_file(root, &wide("c.bin"), Some(500));
        let d = tree.add_file(root, &wide("d.txt"), Some(100));
        tree.seal_dir(root);
        tree.finalize();

        let entries = entries_from_tree(&tree, root);
        let filter = Filter::default();
        assert!(filter.is_empty());
        let generation = ScanId::next();
        let view = filter.evaluate(generation, 11, 2, &entries);

        assert_eq!(view.generation, generation);
        assert_eq!(view.data_revision, 11);
        assert_eq!(view.filter_revision, 2);
        assert_eq!(
            view.matched,
            vec![
                FilterMatch {
                    id: a,
                    bytes: Some(100)
                },
                FilterMatch {
                    id: b,
                    bytes: Some(300)
                },
                FilterMatch {
                    id: c,
                    bytes: Some(500)
                },
                FilterMatch {
                    id: d,
                    bytes: Some(100)
                },
            ]
        );
        assert_eq!(view.matched.len(), 4);
        assert!(view.unresolved.is_empty());
        assert_eq!(view.matched_known_bytes, Some(1000));
        assert_eq!(view.base_known_bytes, Some(1000));
        assert_eq!(view.share_denominator(), Some(1000));
        assert!(!view.overflow);
        assert_eq!(view.known_entries, 4);
        assert_eq!(view.unknown_entries, 0);
        assert_eq!(view.total_entries, 4);

        // The list and the map compare the same shared result.
        let same = filter.evaluate(generation, 11, 2, &entries);
        assert_eq!(view, same);
    }

    #[test]
    fn text_criteria_or_with_threshold_escalation_to_and() {
        let mut tree = Tree::new();
        let root = tree.root();
        let raport_txt = tree.add_file(root, &wide("raport.txt"), Some(100));
        let raport_bin = tree.add_file(root, &wide("raport.bin"), Some(700));
        let koperta_zip = tree.add_file(root, &wide("koperta.zip"), Some(500));
        let raport_hidden = tree.add_file(root, &wide("raport-ukryty.txt"), None);
        tree.seal_dir(root);
        tree.finalize();

        let entries = entries_from_tree(&tree, root);
        let filter = Filter {
            name: Some("raport".into()),
            extension: Some("zip".into()),
            min_bytes: Some(500),
            max_bytes: None,
            age: 0,
        };
        let generation = ScanId::next();
        let view = filter.evaluate(generation, 5, 1, &entries);

        assert_eq!(
            view.matched,
            vec![
                FilterMatch {
                    id: raport_bin,
                    bytes: Some(700)
                },
                FilterMatch {
                    id: koperta_zip,
                    bytes: Some(500)
                },
            ]
        );
        assert_eq!(view.unresolved, vec![raport_hidden]);
        assert_eq!(view.matched_known_bytes, Some(1200));
        assert_eq!(view.base_known_bytes, Some(1300));
        assert_eq!(view.share_denominator(), Some(1200));
        assert_eq!(view.known_entries, 3);
        assert_eq!(view.unknown_entries, 1);
        assert_eq!(view.total_entries, 4);
        assert!(!view.overflow);
        // raport.txt is rejected by the minimum, not promoted.
        assert!(!view.matched.iter().any(|entry| entry.id == raport_txt));
        // The unknown entry is never counted as zero bytes.
        assert!(view.matched.iter().all(|entry| entry.bytes.is_some()));
        assert!(!view.matched.iter().any(|entry| entry.id == raport_hidden));

        let draft = FilterDraft {
            name: " raport ".into(),
            extension: " .zip ".into(),
            min_bytes: " 500 ".into(),
            age: 0,
        };
        let parsed = Filter::from_draft(&draft).unwrap();
        assert_eq!(parsed, filter);
        assert!(!parsed.is_empty());
        assert_eq!(parsed.evaluate(generation, 5, 1, &entries), view);
    }

    #[test]
    fn details_and_coverage_projection() {
        let mut tree = Tree::new();
        let root = tree.root();
        let raport_txt = tree.add_file(root, &wide("raport.txt"), Some(100));
        let raport_bin = tree.add_file(root, &wide("raport.bin"), Some(700));
        let koperta_zip = tree.add_file(root, &wide("koperta.zip"), Some(500));
        let raport_hidden = tree.add_file(root, &wide("raport-ukryty.txt"), None);
        let secret = tree.add_dir(root, &wide("tajny"));
        tree.mark_gap(secret);
        tree.seal_dir(secret);
        tree.seal_dir(root);
        tree.finalize();

        let entries = entries_from_tree(&tree, root);
        let filter = Filter {
            name: Some("raport".into()),
            extension: Some("zip".into()),
            min_bytes: Some(500),
            max_bytes: None,
            age: 0,
        };
        let generation = ScanId::next();
        let view = filter.evaluate(generation, 9, 4, &entries);
        assert_eq!(
            view.matched,
            vec![
                FilterMatch {
                    id: raport_bin,
                    bytes: Some(700)
                },
                FilterMatch {
                    id: koperta_zip,
                    bytes: Some(500)
                },
            ]
        );
        assert_eq!(view.unresolved, vec![raport_hidden]);
        assert_eq!(view.base_known_bytes, Some(1300));

        let issues = vec![CoverageIssue {
            node: secret,
            kind: IssueKind::AccessDenied,
            os_code: Some(5),
        }];
        let coverage = Coverage::from_view(&view, ScanPhase::Partial, None, &issues);
        assert_eq!(coverage.generation, generation);
        assert_eq!(coverage.known_entries, 2);
        assert_eq!(coverage.unknown_entries, 1);
        assert!(!coverage.full);
        assert_eq!(coverage.status, ScanPhase::Partial);
        assert_eq!(coverage.issue_count(), 1);
        assert!(!coverage.issues.is_empty());
        assert_eq!(coverage.issues, issues);
        assert_eq!(coverage.reason, None);

        let base = root_path();
        let details = node_details(&tree, &base, raport_bin, view.share_denominator());
        assert_eq!(details.subject, DetailsSubject::Node(raport_bin));
        assert_eq!(details.name, "raport.bin");
        assert_eq!(details.path, base.join("raport.bin"));
        assert_eq!(details.path, base.join("raport.bin"));
        assert_eq!(details.display_path(), details.path.display().to_string());
        assert!(!details.is_dir);
        assert_eq!(details.size, SizeState::Known(700));
        let share = details.share.expect("share for known size");
        assert_eq!(
            share,
            Share {
                numerator: 700,
                denominator: 1200
            }
        );
        assert_eq!(share.fraction(), 700.0 / 1200.0);
        assert!((share.percent() - 58.333_333_333_333_336).abs() < 1e-9);

        let unknown = node_details(&tree, &base, raport_hidden, view.share_denominator());
        assert_eq!(unknown.subject, DetailsSubject::Node(raport_hidden));
        assert_eq!(unknown.name, "raport-ukryty.txt");
        assert_eq!(unknown.path, base.join("raport-ukryty.txt"));
        assert!(!unknown.is_dir);
        assert_eq!(unknown.size, SizeState::Unknown);
        assert_eq!(unknown.reason.as_deref(), Some("nieznany rozmiar"));
        assert_eq!(unknown.share, None);

        let issue_row = issue_details(&tree, &base, 0, &issues[0]);
        assert_eq!(issue_row.subject, DetailsSubject::Issue(0));
        assert_eq!(issue_row.name, "tajny");
        assert_eq!(issue_row.path, base.join("tajny"));
        assert!(issue_row.is_dir);
        assert_eq!(issue_row.size, SizeState::Unknown);
        let reason = issue_row.reason.as_deref().expect("issue reason");
        assert!(reason.contains(IssueKind::AccessDenied.label()));
        assert!(reason.contains("5"));
        assert_eq!(reason, "brak dostępu (kod 5)");
        assert_eq!(issue_row.share, None);
        assert_eq!(
            issue_row.display_path(),
            base.join("tajny").display().to_string()
        );

        // raport.txt still exists in the tree but is rejected by the threshold.
        let rejected = filter.evaluate(generation, 9, 4, &entries);
        assert!(!rejected.matched.iter().any(|entry| entry.id == raport_txt));
    }

    #[test]
    fn canceled_and_root_failed_scans_keep_their_status() {
        let mut tree = Tree::new();
        let root = tree.root();
        let x = tree.add_file(root, &wide("x.txt"), Some(500));
        let _y = tree.add_file(root, &wide("y.txt"), Some(499));
        let _z = tree.add_file(root, &wide("z.bin"), Some(900));
        let locked = tree.add_dir(root, &wide("acl"));
        tree.mark_gap(locked);
        tree.seal_dir(locked);
        tree.seal_dir(root);
        tree.finalize();

        let entries = entries_from_tree(&tree, root);
        let issues = vec![CoverageIssue {
            node: locked,
            kind: IssueKind::AccessDenied,
            os_code: Some(5),
        }];
        let generation = ScanId::next();
        let filter = Filter {
            name: Some("x".into()),
            extension: None,
            min_bytes: Some(500),
            max_bytes: None,
            age: 0,
        };
        let view = filter.evaluate(generation, 3, 1, &entries);
        assert_eq!(
            view.matched,
            vec![FilterMatch {
                id: x,
                bytes: Some(500)
            }]
        );
        assert_eq!(view.matched_known_bytes, Some(500));
        assert_eq!(view.base_known_bytes, Some(1899));
        assert!(view.unresolved.is_empty());
        let coverage = Coverage::from_view(&view, ScanPhase::Canceled, None, &issues);
        assert_eq!(coverage.status, ScanPhase::Canceled);
        assert_eq!(coverage.known_entries, 1);
        assert_eq!(coverage.unknown_entries, 0);
        assert!(!coverage.full);

        let cleared = Filter::default();
        let cleared_view = cleared.evaluate(generation, 3, 2, &entries);
        assert_eq!(cleared_view.matched_known_bytes, Some(1899));
        assert_eq!(cleared_view.matched.len(), 4);
        let cleared_coverage =
            Coverage::from_view(&cleared_view, ScanPhase::Canceled, None, &issues);
        assert_eq!(cleared_coverage.status, ScanPhase::Canceled);
        assert!(!cleared_coverage.full);

        // Local absence of matches never degrades a clean complete scan.
        let complete_empty = Filter::default().evaluate(ScanId::next(), 0, 0, &[]);
        let complete_coverage =
            Coverage::from_view(&complete_empty, ScanPhase::Complete, None, &[]);
        assert!(complete_coverage.full);
        assert_eq!(complete_coverage.status, ScanPhase::Complete);
        assert_eq!(complete_coverage.issue_count(), 0);

        let generation = ScanId::next();
        let failed_view = Filter::default().evaluate(generation, 0, 0, &[]);
        assert!(failed_view.matched.is_empty());
        assert!(failed_view.unresolved.is_empty());
        assert_eq!(failed_view.matched_known_bytes, Some(0));
        assert_eq!(failed_view.base_known_bytes, Some(0));
        assert!(!failed_view.overflow);
        assert_eq!(failed_view.share_denominator(), None);
        assert_eq!(failed_view.total_entries, 0);
        let failed_coverage = Coverage::from_view(
            &failed_view,
            ScanPhase::RootFailed,
            Some("brak dostępu".into()),
            &[],
        );
        assert_eq!(failed_coverage.generation, generation);
        assert_eq!(failed_coverage.status, ScanPhase::RootFailed);
        assert_eq!(failed_coverage.reason.as_deref(), Some("brak dostępu"));
        assert!(!failed_coverage.full);

        // An issue without an OS code keeps the plain label.
        let no_code_issue = CoverageIssue {
            node: locked,
            kind: IssueKind::Reparse,
            os_code: None,
        };
        let row = issue_details(&tree, &root_path(), 0, &no_code_issue);
        assert_eq!(row.reason.as_deref(), Some("punkt ponownej analizy"));
    }

    #[test]
    fn glob_and_ascii_fast_path_agree() {
        for (pattern, name, expected) in [
            ("*.tmp", "a.TMP", true),
            ("*.tmp", "a.tmp.old", false),
            ("a**?b*", "a0b", true),
            ("?b", "b", false),
            ("*a*b?", "aaaaabx", true),
            ("?.png", "📍.PNG", true),
            ("ŁÓDŹ-??.*", "Łódź-01.txt", true),
            ("*x*y", "xyx", false),
            ("*", "", true),
        ] {
            let f = Filter {
                name: Some(pattern.into()),
                ..Default::default()
            };
            assert_eq!(f.matches_text(name, false), expected, "{pattern} {name}");
            if name.is_ascii() {
                assert_eq!(
                    TextCriteria::new(&f)
                        .matches_ascii_units(&name.encode_utf16().collect::<Vec<_>>(), false),
                    expected
                );
            }
        }
    }
    #[test]
    fn size_units_and_extension_lists() {
        for (s, n) in [
            ("1 GB", 1_000_000_000),
            ("500mib", 500 << 20),
            ("2 TiB", 2 << 40),
            ("3B", 3),
        ] {
            assert_eq!(parse_minimum(s), Some(n));
        }
        assert_eq!(parse_minimum("18446744073709551615 KB"), None);
        let f = Filter::from_draft(&FilterDraft {
            extension: ".MP4, .mkv;żółć".into(),
            ..Default::default()
        })
        .unwrap();
        assert!(f.matches_text("a.mKv", false));
        assert!(f.matches_text("test.ŻÓŁĆ", false));
        assert!(!f.matches_text("a.mp4", true));
        assert!(!f.matches_text("a.mp", false));
    }
    #[test]
    fn size_ranges_are_inclusive_and_unknown_sizes_stay_unresolved() {
        let parse = |s: &str| {
            Filter::from_draft(&FilterDraft {
                min_bytes: s.into(),
                ..Default::default()
            })
        };
        for (text, lo, hi) in [
            ("1 KiB .. 2 KB", Some(1024), Some(2000)),
            ("..0", None, Some(0)),
            ("= 1 MiB", Some(1 << 20), Some(1 << 20)),
            ("5..", Some(5), None),
        ] {
            let f = parse(text).unwrap();
            assert_eq!((f.min_bytes, f.max_bytes), (lo, hi));
            assert!(!f.is_empty());
        }
        for text in [
            "..",
            "5..2",
            "1...2",
            "=5..9",
            "..1.5",
            "..18446744073709551616",
        ] {
            assert!(parse(text).is_err());
        }
        let mut t = Tree::new();
        let root = t.root();
        for n in [Some(0), Some(1), Some(2), Some(3), None] {
            t.add_file(root, &wide("a"), n);
        }
        t.seal_dir(root);
        t.finalize();
        let view = parse("1..2")
            .unwrap()
            .evaluate_tree(ScanId::next(), 1, 1, &t, root);
        assert_eq!(
            (
                view.matched.len(),
                view.matched_known_bytes,
                view.unresolved.len()
            ),
            (2, Some(3), 1)
        );
        let zero = parse("..0")
            .unwrap()
            .evaluate_tree(ScanId::next(), 1, 1, &t, root);
        assert_eq!((zero.matched.len(), zero.unresolved.len()), (1, 1));
    }
    #[cfg(feature = "gui")]
    #[test]
    fn exclusions_override_name_and_fast_suffix_matches_reference() {
        for (name, extension) in [
            ("", "!tmp,!ŻÓŁĆ"),
            ("", "zip,TXT,!txt"),
            ("*.tmp", "!tmp,zip"),
            ("", "żółć,txt,foo"),
            ("", "!longextension"),
        ] {
            let f = Filter::from_draft(&FilterDraft {
                name: name.into(),
                extension: extension.into(),
                min_bytes: "1..2".into(),
                age: 0,
            })
            .unwrap();
            let mut matcher = FileMatcher::new(&f);
            for s in [
                "a.zip",
                "x.tmp",
                "a.TXT",
                "🐱.TXT",
                "b.żółć",
                "a.longextension",
                ".tmp",
                "noext",
                "x.",
                "a.foo",
                "x.tmp",
            ] {
                for n in 0..4 {
                    assert_eq!(
                        matcher.accepts(&wide(s), n, 0),
                        (1..=2).contains(&n) && f.matches_text(s, false),
                        "{s} {extension}"
                    );
                }
            }
            if extension.contains("!tmp") {
                assert!(!f.matches_text("a.TMP", false));
            }
        }
        assert!(
            Filter::from_draft(&FilterDraft {
                extension: "zip,!".into(),
                ..Default::default()
            })
            .is_err()
        );
    }
    #[test]
    fn invalid_minimum_is_rejected_without_creating_a_filter() {
        for bad in ["abc", "-1", "1.5", "18446744073709551616", "0x10", "1 000"] {
            let draft = FilterDraft {
                name: "raport".into(),
                extension: "zip".into(),
                min_bytes: bad.into(),
                age: 0,
            };
            let error = Filter::from_draft(&draft).expect_err(bad);
            assert!(
                error.contains("Minimum") && error.contains("rozmiar"),
                "unexpected message for {bad}: {error}"
            );
        }

        let zero = Filter::from_draft(&FilterDraft {
            min_bytes: "0".into(),
            ..FilterDraft::default()
        })
        .unwrap();
        assert_eq!(zero.min_bytes, Some(0));
        assert_eq!(zero.name, None);
        assert_eq!(zero.extension, None);
        assert!(!zero.is_empty());

        let padded = Filter::from_draft(&FilterDraft {
            min_bytes: " 500 ".into(),
            ..FilterDraft::default()
        })
        .unwrap();
        assert_eq!(padded.min_bytes, Some(500));

        let max = Filter::from_draft(&FilterDraft {
            min_bytes: u64::MAX.to_string(),
            ..FilterDraft::default()
        })
        .unwrap();
        assert_eq!(max.min_bytes, Some(u64::MAX));

        let empty = Filter::from_draft(&FilterDraft {
            name: "   ".into(),
            extension: "  ".into(),
            min_bytes: "\t".into(),
            age: 0,
        })
        .unwrap();
        assert_eq!(empty, Filter::default());
        assert!(empty.is_empty());
    }

    #[test]
    fn edge_cases_of_text_and_threshold_criteria() {
        let mut tree = Tree::new();
        let root = tree.root();
        let small = tree.add_file(root, &wide("raport-maly.bin"), Some(50));
        let exact = tree.add_file(root, &wide("raport-dokladny.bin"), Some(100));
        let big = tree.add_file(root, &wide("raport-duzy.bin"), Some(150));
        let unknown_match = tree.add_file(root, &wide("raport-nieznany.bin"), None);
        let unknown_other = tree.add_file(root, &wide("inny.bin"), None);
        let dir_named = tree.add_dir(root, &wide("raport"));
        let dir_ext = tree.add_dir(root, &wide("raport.zip"));
        tree.seal_dir(dir_named);
        tree.seal_dir(dir_ext);
        tree.seal_dir(root);
        tree.finalize();

        // Text criteria absent: only the minimum applies, unknown entries stay unresolved.
        let threshold_only = Filter {
            name: None,
            extension: None,
            min_bytes: Some(100),
            max_bytes: None,
            age: 0,
        };
        let entries = vec![
            FilterEntry {
                id: small,
                name: "raport-maly.bin".into(),
                is_dir: false,
                bytes: Some(50),
            },
            FilterEntry {
                id: exact,
                name: "raport-dokladny.bin".into(),
                is_dir: false,
                bytes: Some(100),
            },
            FilterEntry {
                id: big,
                name: "raport-duzy.bin".into(),
                is_dir: false,
                bytes: Some(150),
            },
            FilterEntry {
                id: unknown_other,
                name: "inny.bin".into(),
                is_dir: false,
                bytes: None,
            },
        ];
        let view = threshold_only.evaluate(ScanId::next(), 1, 1, &entries);
        assert_eq!(
            view.matched,
            vec![
                FilterMatch {
                    id: exact,
                    bytes: Some(100)
                },
                FilterMatch {
                    id: big,
                    bytes: Some(150)
                },
            ]
        );
        assert_eq!(view.unresolved, vec![unknown_other]);
        assert_eq!(view.matched_known_bytes, Some(250));
        assert_eq!(view.base_known_bytes, Some(300));

        // Unknown entries that fail text criteria are neither matched nor unresolved.
        let named = Filter {
            name: Some("raport".into()),
            extension: None,
            min_bytes: Some(100),
            max_bytes: None,
            age: 0,
        };
        let all = entries_from_tree(&tree, root);
        let view = named.evaluate(ScanId::next(), 1, 1, &all);
        assert_eq!(
            view.matched,
            vec![
                FilterMatch {
                    id: exact,
                    bytes: Some(100)
                },
                FilterMatch {
                    id: big,
                    bytes: Some(150)
                },
            ]
        );
        assert_eq!(view.unresolved, vec![unknown_match]);
        assert!(!view.matched.iter().any(|entry| entry.id == small));
        assert!(!view.unresolved.contains(&unknown_other));
        // Directories named by the criterion may pass text but still fail the minimum.
        assert!(
            !view.matched.iter().any(|entry| entry.id == dir_named)
                && !view.matched.iter().any(|entry| entry.id == dir_ext)
        );
        assert!(!view.unresolved.contains(&dir_named));
        assert!(!view.unresolved.contains(&dir_ext));

        // Trimmed empty text fields mean no criterion.
        let parsed = Filter::from_draft(&FilterDraft {
            name: "   ".into(),
            extension: " . ".into(),
            min_bytes: " 100 ".into(),
            age: 0,
        })
        .unwrap();
        assert_eq!(parsed, threshold_only);

        // Extension criterion strips dots and compares case-insensitively.
        let zip = Filter::from_draft(&FilterDraft {
            extension: "..ZIP".into(),
            ..FilterDraft::default()
        })
        .unwrap();
        assert_eq!(zip.extension.as_deref(), Some("ZIP"));
        let zip_lower = Filter {
            extension: Some("zip".into()),
            ..Filter::default()
        };
        assert_eq!(zip_lower.extension.as_deref(), Some("zip"));
        assert!(zip.matches_text("A.ZIP", false));
        assert!(!zip.matches_text("A.ZIP", true));
        assert!(!zip.matches_text("raport.zip", true));
        assert!(zip_lower.matches_text("raport.zip", false));
        assert!(!zip_lower.matches_text("raport.txt", false));

        // Name criterion applies to directories too; extension does not.
        let name_only = Filter {
            name: Some("RAPORT".into()),
            ..Filter::default()
        };
        assert!(name_only.matches_text("raport", true));
        assert!(name_only.matches_text("Raport-2026.txt", false));
        assert!(!name_only.matches_text("koperta.zip", false));
        let name_and_ext = Filter {
            name: Some("raport".into()),
            extension: Some("zip".into()),
            min_bytes: None,
            max_bytes: None,
            age: 0,
        };
        assert!(name_and_ext.matches_text("raport.zip", true));
        assert!(name_and_ext.matches_text("raport.zip", false));
        assert!(!name_and_ext.matches_text("koperta.zip", true));
        assert!(name_and_ext.matches_text("koperta.zip", false));
        assert!(name_and_ext.matches_text("raport.txt", false));

        // Case-insensitive matching on both sides.
        let upper = Filter {
            name: Some("RAPORT".into()),
            extension: Some("TXT".into()),
            min_bytes: None,
            max_bytes: None,
            age: 0,
        };
        assert!(upper.matches_text("raport.txt", false));
        assert!(upper.matches_text("A.TXT", false));
        let txt = Filter {
            extension: Some("txt".into()),
            ..Filter::default()
        };
        assert!(txt.matches_text("A.TXT", false));
        assert!(txt.matches_text("a.TxT", false));

        // Names without an extension never match an extension criterion.
        for name in [".gitignore", "bez_kropki", "koncowka."] {
            assert!(!txt.matches_text(name, false), "{name}");
        }
        assert!(
            !Filter {
                extension: Some("gitignore".into()),
                ..Filter::default()
            }
            .matches_text(".gitignore", false)
        );
        assert!(
            Filter {
                name: Some("bez".into()),
                ..Filter::default()
            }
            .matches_text("bez_kropki", false)
        );

        // No text criteria matches any name, directory or file.
        assert!(Filter::default().matches_text("cokolwiek", true));
        assert!(Filter::default().matches_text("cokolwiek.bin", false));
    }

    #[test]
    fn overflow_and_zero_sizes() {
        let mut tree = Tree::new();
        let root = tree.root();
        let max = tree.add_file(root, &wide("max.bin"), Some(u64::MAX));
        let one = tree.add_file(root, &wide("jeden.bin"), Some(1));
        let zero_file = tree.add_file(root, &wide("zero.bin"), Some(0));
        let empty_dir = tree.add_dir(root, &wide("pusty"));
        let partial_dir = tree.add_dir(root, &wide("czesciowy"));
        let overflow_dir = tree.add_dir(root, &wide("przepelniony"));
        tree.add_file(partial_dir, &wide("znany.bin"), Some(5));
        tree.add_file(overflow_dir, &wide("max.bin"), Some(u64::MAX));
        tree.add_file(overflow_dir, &wide("jeden.bin"), Some(1));
        tree.seal_dir(overflow_dir);
        tree.seal_dir(empty_dir);
        tree.seal_dir(root);
        tree.finalize();
        let base = root_path();

        let entries = entries_from_tree(&tree, root);
        let generation = ScanId::next();
        let view = Filter::default().evaluate(generation, 0, 0, &entries);
        assert_eq!(view.base_known_bytes, None);
        assert_eq!(view.matched_known_bytes, None);
        assert!(view.overflow);
        assert_eq!(view.share_denominator(), None);

        let max_only = Filter {
            name: Some("max".into()),
            extension: None,
            min_bytes: None,
            max_bytes: None,
            age: 0,
        };
        let view = max_only.evaluate(generation, 0, 0, &entries);
        // max.bin plus the overflowing directory both match the name.
        assert!(view.matched.iter().any(|entry| entry.id == max));
        assert_eq!(view.base_known_bytes, None);
        assert!(view.overflow);

        let single = Filter {
            name: Some("jeden".into()),
            extension: None,
            min_bytes: None,
            max_bytes: None,
            age: 0,
        };
        let only_one = vec![FilterEntry {
            id: one,
            name: "jeden.bin".into(),
            is_dir: false,
            bytes: Some(1),
        }];
        let view = single.evaluate(generation, 0, 0, &only_one);
        assert_eq!(view.matched_known_bytes, Some(1));
        assert_eq!(view.base_known_bytes, Some(1));
        assert!(!view.overflow);

        // Known zero stays known and gets no share without a positive denominator.
        let zero = node_details(&tree, &base, zero_file, Some(0));
        assert_eq!(zero.size, SizeState::Known(0));
        assert_eq!(zero.reason, None);
        assert_eq!(zero.share, None);
        let zero_no_denominator = node_details(&tree, &base, zero_file, None);
        assert_eq!(zero_no_denominator.size, SizeState::Known(0));
        assert_eq!(zero_no_denominator.share, None);

        // A sealed empty directory is known as zero bytes.
        let known_empty = node_details(&tree, &base, empty_dir, Some(10));
        assert!(known_empty.is_dir);
        assert_eq!(known_empty.size, SizeState::Known(0));
        assert_eq!(known_empty.reason, None);

        // An unsealed directory with no known bytes is unknown, not zero.
        let incomplete_dir = tree.add_dir(partial_dir, &wide("niedomkniety"));
        tree.finalize();
        let unknown_dir = node_details(&tree, &base, incomplete_dir, Some(10));
        assert!(unknown_dir.is_dir);
        assert_eq!(unknown_dir.size, SizeState::Unknown);
        assert_eq!(
            unknown_dir.reason.as_deref(),
            Some("brak znanych danych o rozmiarze")
        );
        assert_eq!(unknown_dir.share, None);

        // An incomplete directory with known bytes is still known (completeness lives elsewhere).
        let partial = node_details(&tree, &base, partial_dir, Some(10));
        assert!(partial.is_dir);
        assert_eq!(partial.size, SizeState::Known(5));
        assert_eq!(partial.reason, None);
        assert_eq!(
            partial.share,
            Some(Share {
                numerator: 5,
                denominator: 10
            })
        );

        // Overflowed aggregate directory reports overflow.
        let overflow = node_details(&tree, &base, overflow_dir, Some(10));
        assert!(overflow.is_dir);
        assert_eq!(overflow.size, SizeState::Overflow);
        assert_eq!(
            overflow.reason.as_deref(),
            Some("rozmiar przekracza zakres")
        );
        assert_eq!(overflow.share, None);

        // The root has an empty name.
        let root_details = node_details(&tree, &base, root, None);
        assert_eq!(root_details.name, "");
        assert!(root_details.is_dir);
        assert_eq!(root_details.path, base);
    }

    #[test]
    fn entries_from_tree_follow_child_order_and_sizes() {
        let mut tree = Tree::new();
        let root = tree.root();
        let dir = tree.add_dir(root, &wide("Łódź"));
        let known = tree.add_file(root, &wide("znany.bin"), Some(10));
        let zero = tree.add_file(root, &wide("zero.bin"), Some(0));
        let unknown = tree.add_file(root, &wide("nieznany.bin"), None);
        let inner_a = tree.add_file(dir, &wide("a.bin"), Some(5));
        let inner_b = tree.add_file(dir, &wide("b.bin"), Some(7));
        let inner_unknown = tree.add_file(dir, &wide("c.bin"), None);
        tree.seal_dir(dir);
        tree.seal_dir(root);
        tree.finalize();

        let entries = entries_from_tree(&tree, root);
        assert_eq!(
            entries,
            vec![
                FilterEntry {
                    id: dir,
                    name: "Łódź".into(),
                    is_dir: true,
                    bytes: Some(12),
                },
                FilterEntry {
                    id: known,
                    name: "znany.bin".into(),
                    is_dir: false,
                    bytes: Some(10),
                },
                FilterEntry {
                    id: zero,
                    name: "zero.bin".into(),
                    is_dir: false,
                    bytes: Some(0),
                },
                FilterEntry {
                    id: unknown,
                    name: "nieznany.bin".into(),
                    is_dir: false,
                    bytes: None,
                },
            ]
        );

        let inner = entries_from_tree(&tree, dir);
        assert_eq!(inner.len(), 3);
        assert_eq!(inner[0].id, inner_a);
        assert_eq!(inner[1].id, inner_b);
        assert_eq!(inner[2].id, inner_unknown);
        assert_eq!(inner[0].bytes, Some(5));
        assert_eq!(inner[1].bytes, Some(7));
        assert_eq!(inner[2].bytes, None);
        assert!(inner.iter().all(|entry| !entry.is_dir));

        // Lossy UTF-16 display for a lone surrogate name.
        let mut lossy_tree = Tree::new();
        let lossy_root = lossy_tree.root();
        let lone = lossy_tree.add_file(lossy_root, &[0x0066, 0xDC00], Some(2));
        lossy_tree.finalize();
        let lossy = entries_from_tree(&lossy_tree, lossy_root);
        assert_eq!(lossy.len(), 1);
        assert_eq!(lossy[0].id, lone);
        assert_eq!(lossy[0].name, "f\u{FFFD}");
    }

    #[test]
    fn evaluation_is_deterministic_and_purely_in_memory() {
        let mut tree = Tree::new();
        let root = tree.root();
        tree.add_file(root, &wide("raport.txt"), Some(100));
        tree.add_file(root, &wide("raport.bin"), Some(700));
        tree.add_file(root, &wide("koperta.zip"), Some(500));
        tree.add_file(root, &wide("raport-ukryty.txt"), None);
        tree.seal_dir(root);
        tree.finalize();

        let entries = entries_from_tree(&tree, root);
        let filter = Filter {
            name: Some("raport".into()),
            extension: Some("zip".into()),
            min_bytes: Some(500),
            max_bytes: None,
            age: 0,
        };
        let generation = ScanId::next();
        let first = filter.evaluate(generation, 7, 1, &entries);
        let second = filter.evaluate(generation, 7, 1, &entries);
        assert_eq!(first, second);

        // Changing only the filter revision changes only that field.
        let mut bumped = filter.evaluate(generation, 7, 2, &entries);
        assert_eq!(bumped.filter_revision, 2);
        assert_eq!(bumped.matched, first.matched);
        assert_eq!(bumped.unresolved, first.unresolved);
        assert_eq!(bumped.matched_known_bytes, first.matched_known_bytes);
        assert_eq!(bumped.base_known_bytes, first.base_known_bytes);
        bumped.filter_revision = first.filter_revision;
        assert_eq!(bumped, first);

        // A different filter changes the result over the same data.
        let narrowed = Filter {
            name: None,
            extension: Some("zip".into()),
            min_bytes: Some(500),
            max_bytes: None,
            age: 0,
        };
        let narrowed_view = narrowed.evaluate(generation, 7, 3, &entries);
        assert_ne!(narrowed_view.matched, first.matched);
        assert_eq!(narrowed_view.matched_known_bytes, Some(500));
        assert!(narrowed_view.unresolved.is_empty());

        // The module does no disk I/O: the production code never references std::fs.
        let source = include_str!("filter.rs");
        let production = source
            .split("#[cfg(test)]")
            .next()
            .expect("production section");
        assert!(!production.contains("std::fs"));
        assert!(!production.contains("fs::"));
        assert!(!production.contains("include_str!"));
    }

    #[test]
    fn unicode_and_mixed_case_text_matching() {
        let lodz = Filter {
            name: Some("łódź".into()),
            ..Filter::default()
        };
        assert!(lodz.matches_text("Łódź.txt", false));
        assert!(lodz.matches_text("ŁÓDŹ", true));
        assert!(lodz.matches_text("moja-Łódź-2026.bin", false));
        assert!(!lodz.matches_text("lodz.txt", false));

        let upper_lodz = Filter {
            name: Some("ŁÓDŹ".into()),
            ..Filter::default()
        };
        assert!(upper_lodz.matches_text("łódź.txt", false));
        assert!(upper_lodz.matches_text("Łódź.txt", false));

        let raport = Filter {
            name: Some("raport".into()),
            ..Filter::default()
        };
        assert!(raport.matches_text("RAport.bin", false));
        let upper_raport = Filter {
            name: Some("RAPORT".into()),
            ..Filter::default()
        };
        assert!(upper_raport.matches_text("raport.bin", false));
        // ASCII criterion against a non-ASCII name still goes through the lowercase fallback.
        assert!(upper_raport.matches_text("Łódź-raport.bin", false));

        // Non-ASCII extension criterion, files only.
        let ext = Filter {
            extension: Some("łódź".into()),
            ..Filter::default()
        };
        assert!(ext.matches_text("plik.ŁÓDŹ", false));
        assert!(!ext.matches_text("plik.ŁÓDŹ", true));
        assert!(!ext.matches_text("plik.lodz", false));

        // Unicode lowercasing can map a non-ASCII character to ASCII (Kelvin sign).
        let k = Filter {
            name: Some("k".into()),
            ..Filter::default()
        };
        assert!(k.matches_text("plan.\u{212A}", false));
        let kelvin = Filter {
            name: Some("\u{212A}".into()),
            ..Filter::default()
        };
        assert!(kelvin.matches_text("plan-k.txt", false));

        // The evaluation path uses the same prepared criteria.
        let mut tree = Tree::new();
        let root = tree.root();
        let lodz_file = tree.add_file(root, &wide("Łódź.txt"), Some(10));
        let raport_file = tree.add_file(root, &wide("RAport.bin"), Some(20));
        tree.seal_dir(root);
        tree.finalize();
        let entries = entries_from_tree(&tree, root);
        let view = lodz.evaluate(ScanId::next(), 1, 1, &entries);
        assert_eq!(
            view.matched,
            vec![FilterMatch {
                id: lodz_file,
                bytes: Some(10)
            }]
        );
        let view = raport.evaluate(ScanId::next(), 1, 1, &entries);
        assert_eq!(
            view.matched,
            vec![FilterMatch {
                id: raport_file,
                bytes: Some(20)
            }]
        );
    }

    #[test]
    fn extension_only_and_name_only_evaluations() {
        let mut tree = Tree::new();
        let root = tree.root();
        let zip = tree.add_file(root, &wide("archiwum.ZIP"), Some(100));
        let txt = tree.add_file(root, &wide("raport.txt"), Some(200));
        let hidden_zip = tree.add_file(root, &wide("raport-ukryty.zip"), None);
        let dir_zip = tree.add_dir(root, &wide("folder.zip"));
        tree.seal_dir(dir_zip);
        tree.seal_dir(root);
        tree.finalize();
        let entries = entries_from_tree(&tree, root);
        let generation = ScanId::next();

        // Extension-only: files only (unknown size included), never directories, even `folder.zip`.
        let extension_only = Filter {
            extension: Some("zip".into()),
            ..Filter::default()
        };
        let view = extension_only.evaluate(generation, 2, 1, &entries);
        assert_eq!(
            view.matched,
            vec![
                FilterMatch {
                    id: zip,
                    bytes: Some(100)
                },
                FilterMatch {
                    id: hidden_zip,
                    bytes: None
                },
            ]
        );
        assert!(view.unresolved.is_empty());
        assert_eq!(view.matched_known_bytes, Some(100));
        assert_eq!(view.base_known_bytes, Some(300));
        assert_eq!(view.known_entries, 3);
        assert_eq!(view.unknown_entries, 1);
        assert_eq!(view.total_entries, 4);

        // Name-only: directories are included as well, case-insensitively.
        let name_only = Filter {
            name: Some("RAPORT".into()),
            ..Filter::default()
        };
        let view = name_only.evaluate(generation, 2, 1, &entries);
        assert_eq!(
            view.matched,
            vec![
                FilterMatch {
                    id: txt,
                    bytes: Some(200)
                },
                FilterMatch {
                    id: hidden_zip,
                    bytes: None
                },
            ]
        );
        assert!(view.unresolved.is_empty());
        assert_eq!(view.matched_known_bytes, Some(200));
        assert_eq!(view.base_known_bytes, Some(300));
        assert_eq!(view.total_entries, 4);
    }

    #[test]
    fn empty_filter_fast_path_matches_hand_built_view() {
        let mut tree = Tree::new();
        let root = tree.root();
        let a = tree.add_file(root, &wide("a.txt"), Some(100));
        let b = tree.add_file(root, &wide("b.bin"), None);
        let d = tree.add_dir(root, &wide("katalog"));
        tree.seal_dir(d);
        tree.seal_dir(root);
        tree.finalize();
        let entries = entries_from_tree(&tree, root);
        let generation = ScanId::next();
        let view = Filter::default().evaluate(generation, 4, 6, &entries);

        let expected = FilterView {
            generation,
            data_revision: 4,
            filter_revision: 6,
            matched: vec![
                FilterMatch {
                    id: a,
                    bytes: Some(100),
                },
                FilterMatch { id: b, bytes: None },
                FilterMatch {
                    id: d,
                    bytes: Some(0),
                },
            ],
            unresolved: Vec::new(),
            matched_known_bytes: Some(100),
            base_known_bytes: Some(100),
            overflow: false,
            known_entries: 2,
            unknown_entries: 1,
            total_entries: 3,
        };
        assert_eq!(view, expected);
        assert_eq!(entries.len(), 3);
    }

    #[test]
    fn text_matching_matches_unicode_lowercase_reference() {
        fn reference_matches(filter: &Filter, name: &str, is_dir: bool) -> bool {
            if filter.name.is_none() && filter.extension.is_none() {
                return true;
            }
            let lowered_name = name.to_lowercase();
            let name_matches = filter
                .name
                .as_ref()
                .is_some_and(|criterion| lowered_name.contains(&criterion.to_lowercase()));
            let extension_matches = !is_dir
                && filter.extension.as_ref().is_some_and(|criterion| {
                    file_extension(name).is_some_and(|extension| {
                        extension.to_lowercase() == criterion.to_lowercase()
                    })
                });
            name_matches || extension_matches
        }

        let names = [
            "RAPORT.TXT",
            "raport.txt",
            "RAport.bin",
            "Łódź.txt",
            "ŁÓDŹ.TXT",
            "moja-łódź-2026.bin",
            "İstanbul.txt",
            "stra\u{00DF}e.txt",
            "plan.\u{212A}",
            ".\u{212A}",
            "plik.ŁÓDŹ",
            "Σ",
            "ΟΔΟΣ.txt",
            "ΟΔΟΣ-Σ.Σ",
            "plik.ΟΔΟΣ",
            ".gitignore",
            "bez_kropki",
            "koncowka.",
        ];
        let filters = [
            Filter::default(),
            Filter {
                name: Some("raport".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("RAPORT".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("łódź".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("ŁÓDŹ".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("i".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("İ".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("k".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("\u{212A}".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("\u{00DF}".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("σ".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("ς".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("ΟΔΟΣ".into()),
                ..Filter::default()
            },
            Filter {
                extension: Some("οδος".into()),
                ..Filter::default()
            },
            Filter {
                extension: Some("ς".into()),
                ..Filter::default()
            },
            Filter {
                extension: Some("txt".into()),
                ..Filter::default()
            },
            Filter {
                extension: Some("TXT".into()),
                ..Filter::default()
            },
            Filter {
                extension: Some("łódź".into()),
                ..Filter::default()
            },
            Filter {
                extension: Some("\u{212A}".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("raport".into()),
                extension: Some("zip".into()),
                min_bytes: None,
                max_bytes: None,
                age: 0,
            },
            Filter {
                name: Some("łódź".into()),
                extension: Some("txt".into()),
                min_bytes: None,
                max_bytes: None,
                age: 0,
            },
        ];
        for filter in &filters {
            for name in names {
                for is_dir in [false, true] {
                    assert_eq!(
                        filter.matches_text(name, is_dir),
                        reference_matches(filter, name, is_dir),
                        "filter {filter:?} name {name:?} is_dir {is_dir}"
                    );
                }
            }
        }
    }

    #[test]
    fn evaluate_tree_matches_entry_reference_for_mixed_names() {
        let mut tree = Tree::new();
        let root = tree.root();
        let mut surrogate_units = wide("f");
        surrogate_units.push(0xDC00);
        surrogate_units.extend(wide(".txt"));
        let mut surrogate_dir_units = wide("katalog-");
        surrogate_dir_units.push(0xDC00);
        let surrogate = tree.add_file(root, &surrogate_units, Some(40));
        let surrogate_dir = tree.add_dir(root, &surrogate_dir_units);
        tree.seal_dir(surrogate_dir);
        let lodz_dir = tree.add_dir(root, &wide("Łódź.ZIP"));
        let inner = tree.add_file(lodz_dir, &wide("Wnętrze.TXT"), Some(7));
        let inner_unknown = tree.add_file(lodz_dir, &wide("plan.\u{212A}"), None);
        tree.seal_dir(lodz_dir);
        tree.add_file(root, &wide("RAPORT.TXT"), Some(300));
        tree.add_file(root, &wide("Łódź.txt"), Some(250));
        tree.add_file(root, &wide("ŁÓDŹ.TXT"), Some(200));
        tree.add_file(root, &wide("raport-ukryty.zip"), None);
        tree.add_file(root, &wide("plan.\u{212A}"), Some(150));
        tree.add_file(root, &wide("plik.ŁÓDŹ"), Some(120));
        tree.add_file(root, &wide("bez_kropki"), Some(5));
        tree.add_file(root, &wide(".gitignore"), Some(6));
        tree.add_file(root, &wide("ΟΔΟΣ.Σ"), Some(80));
        tree.add_file(root, &wide("max.bin"), Some(u64::MAX));
        tree.add_file(root, &wide("jeden.bin"), Some(1));
        tree.seal_dir(root);
        tree.finalize();

        let entries = entries_from_tree(&tree, root);
        let filters = [
            Filter::default(),
            Filter {
                name: Some("raport".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("RAPORT".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("łódź".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("ŁÓDŹ".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("\u{212A}".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("σ".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("ΟΔΟΣ".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("\u{FFFD}".into()),
                ..Filter::default()
            },
            Filter {
                extension: Some("txt".into()),
                ..Filter::default()
            },
            Filter {
                extension: Some("TXT".into()),
                ..Filter::default()
            },
            Filter {
                extension: Some("łódź".into()),
                ..Filter::default()
            },
            Filter {
                extension: Some("\u{212A}".into()),
                ..Filter::default()
            },
            Filter {
                extension: Some("Σ".into()),
                ..Filter::default()
            },
            Filter {
                min_bytes: Some(100),
                ..Filter::default()
            },
            Filter {
                name: Some("raport".into()),
                extension: Some("zip".into()),
                min_bytes: Some(100),
                max_bytes: None,
                age: 0,
            },
            Filter {
                name: Some("łódź".into()),
                extension: Some("txt".into()),
                min_bytes: Some(0),
                max_bytes: None,
                age: 0,
            },
        ];
        let generation = ScanId::next();
        for filter in &filters {
            let reference = filter.evaluate(generation, 7, 9, &entries);
            let optimized = filter.evaluate_tree(generation, 7, 9, &tree, root);
            assert_eq!(optimized, reference, "filter {filter:?}");
        }

        // Nested folder: same equivalence over the directory's own children.
        let inner_entries = entries_from_tree(&tree, lodz_dir);
        let nested = Filter {
            name: Some("Wn".into()),
            extension: Some("txt".into()),
            min_bytes: Some(5),
            max_bytes: None,
            age: 0,
        };
        assert_eq!(
            nested.evaluate_tree(generation, 7, 9, &tree, lodz_dir),
            nested.evaluate(generation, 7, 9, &inner_entries)
        );
        assert!(inner_entries.iter().any(|entry| entry.id == inner));
        assert!(inner_entries.iter().any(|entry| entry.id == inner_unknown));
        assert!(entries.iter().any(|entry| entry.id == surrogate));
    }

    #[test]
    fn ascii_unit_helpers_agree_with_str_implementations() {
        let names = [
            "",
            "a",
            "A",
            ".",
            "..",
            "...",
            "raport.txt",
            "RAPORT.TXT",
            ".gitignore",
            "koncowka.",
            "a.b.c",
            "..zip",
            "file. zip",
            "file. ZIP ",
            "bez kropki",
            "a b.c d",
        ];
        let needles = [
            "", "a", "A", "ra", "RA", ".", "zip", "ZIP", " txt", "txt", "x",
        ];
        for name in names {
            let units = wide(name);
            assert_eq!(
                file_extension_ascii(&units).map(|ext| String::from_utf16(ext).unwrap()),
                file_extension(name).map(str::to_string),
                "extension {name:?}"
            );
            for needle in needles {
                assert_eq!(
                    contains_ignore_ascii_case_units(&units, needle.as_bytes()),
                    contains_ignore_ascii_case(name, needle),
                    "contains {name:?} {needle:?}"
                );
            }
        }
    }

    #[test]
    fn ascii_fast_path_matches_entry_reference_for_ascii_and_unicode() {
        let mut tree = Tree::new();
        let root = tree.root();
        tree.add_file(root, &wide("RAPORT.TXT"), Some(300));
        tree.add_file(root, &wide("raport.txt"), Some(100));
        tree.add_file(root, &wide("raport-ukryty.zip"), None);
        tree.add_file(root, &wide("plik.ŁÓDŹ"), Some(120));
        tree.add_file(root, &wide("Łódź.txt"), Some(250));
        tree.add_file(root, &wide("file. zip"), Some(10));
        tree.add_file(root, &wide("file. ZIP "), Some(11));
        tree.add_file(root, &wide("file. .ZIP"), Some(12));
        tree.add_file(root, &wide(".gitignore"), Some(6));
        tree.add_file(root, &wide("..zip"), Some(8));
        tree.add_file(root, &wide("koncowka."), Some(3));
        tree.add_file(root, &wide("a.b.c.TxT"), Some(7));
        tree.add_file(root, &wide("ABC"), Some(5));
        tree.add_file(root, &wide("plan.\u{212A}"), Some(150));
        tree.add_file(root, &wide("ΟΔΟΣ.Σ"), Some(80));
        tree.add_file(root, &wide("bez_kropki"), Some(4));
        let dir_zip = tree.add_dir(root, &wide("folder.ZIP"));
        tree.add_file(dir_zip, &wide("wnetrze.TXT"), Some(9));
        tree.add_file(dir_zip, &wide("RAport.bin"), None);
        let dir_lodz = tree.add_dir(dir_zip, &wide("Łódź"));
        tree.add_file(dir_lodz, &wide("Iksiński.txt"), Some(2));
        tree.seal_dir(dir_lodz);
        tree.seal_dir(dir_zip);
        tree.seal_dir(root);
        tree.finalize();

        let entries = entries_from_tree(&tree, root);
        let filters = [
            Filter::default(),
            Filter {
                name: Some("raport".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("RAPORT".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("a".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("ZIP".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("txt".into()),
                ..Filter::default()
            },
            Filter {
                name: Some(String::new()),
                ..Filter::default()
            },
            Filter {
                name: Some("łódź".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("ŁÓDŹ".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("\u{212A}".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("σ".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("\u{FFFD}".into()),
                ..Filter::default()
            },
            Filter {
                extension: Some("zip".into()),
                ..Filter::default()
            },
            Filter {
                extension: Some("ZIP".into()),
                ..Filter::default()
            },
            Filter {
                extension: Some("txt".into()),
                ..Filter::default()
            },
            Filter {
                extension: Some(" zip".into()),
                ..Filter::default()
            },
            Filter {
                extension: Some("ZIP ".into()),
                ..Filter::default()
            },
            Filter {
                extension: Some(".ZIP".into()),
                ..Filter::default()
            },
            Filter {
                extension: Some("gitignore".into()),
                ..Filter::default()
            },
            Filter {
                extension: Some(String::new()),
                ..Filter::default()
            },
            Filter {
                extension: Some("łódź".into()),
                ..Filter::default()
            },
            Filter {
                extension: Some("ŁÓDŹ".into()),
                ..Filter::default()
            },
            Filter {
                extension: Some("\u{212A}".into()),
                ..Filter::default()
            },
            Filter {
                extension: Some("Σ".into()),
                ..Filter::default()
            },
            Filter {
                name: Some("raport".into()),
                extension: Some("zip".into()),
                min_bytes: None,
                max_bytes: None,
                age: 0,
            },
            Filter {
                name: Some("łódź".into()),
                extension: Some("TXT".into()),
                min_bytes: None,
                max_bytes: None,
                age: 0,
            },
            Filter {
                name: Some("file.".into()),
                extension: Some("ZIP".into()),
                min_bytes: None,
                max_bytes: None,
                age: 0,
            },
        ];
        let generation = ScanId::next();
        for filter in &filters {
            for min_bytes in [None, Some(0), Some(100), Some(500)] {
                let candidate = Filter {
                    min_bytes,
                    ..filter.clone()
                };
                let reference = candidate.evaluate(generation, 5, 8, &entries);
                let optimized = candidate.evaluate_tree(generation, 5, 8, &tree, root);
                assert_eq!(optimized, reference, "filter {candidate:?}");
            }
        }

        // Nested folders: an ASCII-named directory and a non-ASCII-named one.
        for folder in [dir_zip, dir_lodz] {
            let inner_entries = entries_from_tree(&tree, folder);
            for filter in &filters {
                for min_bytes in [None, Some(0), Some(5)] {
                    let candidate = Filter {
                        min_bytes,
                        ..filter.clone()
                    };
                    let reference = candidate.evaluate(generation, 5, 8, &inner_entries);
                    let optimized = candidate.evaluate_tree(generation, 5, 8, &tree, folder);
                    assert_eq!(
                        optimized, reference,
                        "filter {candidate:?} folder {folder:?}"
                    );
                }
            }
        }
    }

    /// Synthetic folder with 10,000 mixed children (80% ASCII names, 20% with
    /// Polish letters; `.txt`/`.bin`/`.jpg` files plus directories). Prints the
    /// median `evaluate_tree` time for each filter variant.
    #[test]
    #[ignore = "Release benchmark: synthetic folder with 10,000 mixed children"]
    fn measure_filter_evaluation() {
        use std::hint::black_box;
        use std::time::Instant;

        let ascii_prefixes = [
            "log", "data", "report", "alpha", "file", "app", "cat", "beta",
        ];
        let polish_prefixes = [
            "łąka",
            "żółć",
            "ćma",
            "źródło",
            "świat",
            "łódź",
            "ąkacja",
            "ęka",
        ];
        let extensions = ["txt", "bin", "jpg"];

        let mut tree = Tree::new();
        let root = tree.root();
        for i in 0..10_000usize {
            let polish = i % 5 == 0;
            let prefix = if polish {
                polish_prefixes[(i / 5) % polish_prefixes.len()]
            } else {
                ascii_prefixes[i % ascii_prefixes.len()]
            };
            if i % 10 == 0 {
                let name = format!("{prefix}-{i:05}");
                let dir = tree.add_dir(root, &wide(&name));
                tree.add_file(dir, &wide(&format!("child-{i:05}.bin")), Some(512));
                tree.seal_dir(dir);
            } else {
                let name = format!("{prefix}-{i:05}.{}", extensions[i % extensions.len()]);
                let size = ((i as u64) * 37 % 1_000) + 1;
                tree.add_file(root, &wide(&name), Some(size));
            }
        }
        tree.seal_dir(root);
        tree.finalize();

        let entries = tree.children(root).count();
        assert_eq!(entries, 10_000);
        let cases: [(&str, Filter); 6] = [
            ("empty", Filter::default()),
            (
                "name_a",
                Filter {
                    name: Some("a".into()),
                    ..Filter::default()
                },
            ),
            (
                "name_ascii_log",
                Filter {
                    name: Some("log".into()),
                    ..Filter::default()
                },
            ),
            (
                "name_polish_łą",
                Filter {
                    name: Some("łą".into()),
                    ..Filter::default()
                },
            ),
            (
                "extension_txt",
                Filter {
                    extension: Some("txt".into()),
                    ..Filter::default()
                },
            ),
            (
                "min_bytes_500",
                Filter {
                    min_bytes: Some(500),
                    ..Filter::default()
                },
            ),
        ];
        let repeats = 20;
        let generation = ScanId::next();
        for (label, filter) in &cases {
            let mut samples = Vec::with_capacity(repeats);
            let mut matched = 0usize;
            for _ in 0..repeats {
                let start = Instant::now();
                let view = filter.evaluate_tree(generation, 1, 1, &tree, root);
                samples.push(start.elapsed());
                matched = view.matched.len();
                black_box(&view);
            }
            samples.sort();
            let median = samples[samples.len() / 2];
            let min = samples[0];
            let max = samples[samples.len() - 1];
            eprintln!(
                "FILTER {label:<16} median={median:>9?} min={min:>9?} max={max:>9?} matched={matched} entries={entries} repeats={repeats}"
            );
            assert!(matched > 0, "case {label} matched nothing");
            if filter.is_empty() {
                assert_eq!(matched, entries);
            }
        }
    }
}
