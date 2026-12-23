//! Redaction of personal paths and names in diagnostic text.
//!
//! Three passes, in order:
//!
//! 1. **Paths.** Windows drive paths (`C:\…`, `C:/…`), UNC and verbatim paths (`\\server\…`,
//!    `\\?\C:\…`), Unix paths (`/home/…`) and `~/…`, also in escaped form (`C:\\Users\\…` as
//!    `Debug` and JSON print them). The user's home becomes `<home>`, the folder after `Users`
//!    or `home` becomes `<user>`, and every other component that isn't on a short list of
//!    well-known, impersonal names (`AppData`, `Program Files`, `Framecut`, …) becomes a
//!    placeholder `<name-1a2b3c>`, keeping a media extension (`<name-1a2b3c>.mov`).
//! 2. **Media file names** standing alone (`decoding C0075.MP4`), recognized by extension. Of
//!    names of several words only those the app registered are found whole, so they go first.
//! 3. **Words the app registers**: the user and computer names, clip names from the catalog.
//!
//! Placeholders are stable within one [`Redactor`] (the same name always gives the same
//! placeholder, case-insensitively), so a report stays readable: "the same file failed
//! twice". They come from a hash keyed randomly per redactor, so they can't be looked up
//! across reports.

use std::collections::HashSet;
use std::hash::{BuildHasher, RandomState};
use std::path::Path;

/// Path components that say nothing about the user, compared case-insensitively.
const KEEP_COMPONENTS: &[&str] = &[
    ".",
    "..",
    "?",
    "unc",
    "users",
    "home",
    "appdata",
    "local",
    "locallow",
    "roaming",
    "programdata",
    "program files",
    "program files (x86)",
    "windows",
    "system32",
    "syswow64",
    "temp",
    "tmp",
    "var",
    "usr",
    "opt",
    "etc",
    "lib",
    "bin",
    "share",
    "mnt",
    "media",
    "volumes",
    "private",
    "library",
    "application support",
    "caches",
    "cache",
    ".cache",
    ".config",
    ".local",
    "documents",
    "desktop",
    "downloads",
    "videos",
    "movies",
    "pictures",
    "music",
    "onedrive",
    "dcim",
    "framecut",
    "logs",
    "sessions",
    "traces",
    "crashes",
    "crashdumps",
    "dumps",
    "proxies",
    "proxy",
    "thumbnails",
    "waveforms",
    ".cargo",
    "registry",
    "src",
    "rustc",
    ".rustup",
    "toolchains",
    "target",
    "release",
    "debug",
    "deps",
    "crates",
];

/// Extensions of files that never name anything personal: kept as they are in paths.
const KEEP_EXTENSIONS: &[&str] = &[
    "dll", "exe", "pdb", "so", "dylib", "rs", "log", "wgsl", "hlsl", "dmp",
];

/// Extensions of data files: redacted names, but the type is kept on the placeholder.
const DATA_EXTENSIONS: &[&str] = &["json", "jsonl", "txt", "toml", "csv", "zip", "bak", "tmp"];

/// Extensions of media, project and sidecar files, redacted wherever they appear.
const MEDIA_EXTENSIONS: &[&str] = &[
    "mov", "mp4", "m4v", "mxf", "mts", "m2ts", "avi", "mkv", "webm", "braw", "r3d", "ari", "crm",
    "insv", "lrv", "lrf", "thm", "wav", "aif", "aiff", "mp3", "m4a", "aac", "flac", "ogg", "opus",
    "caf", "jpg", "jpeg", "png", "tif", "tiff", "dng", "heic", "heif", "exr", "dpx", "cube", "3dl",
    "framecut", "xml", "fcpxml", "edl", "srt", "vtt", "aaf", "otio",
];

/// The longest file name file systems allow, in characters. What comes after that many isn't the
/// name any more (which also keeps a very long line from taking long).
const LONGEST_NAME: usize = 255;

/// Registered words shorter than this many characters are replaced only as whole words.
const WHOLE_WORD_BELOW: usize = 5;

/// Removes personal paths and names from text. See the module docs.
#[derive(Debug, Clone)]
pub struct Redactor {
    home: Vec<String>,
    words: Vec<(Vec<char>, String)>,
    keep: HashSet<String>,
    key: RandomState,
}

impl Default for Redactor {
    fn default() -> Redactor {
        Redactor::new()
    }
}

impl Redactor {
    pub fn new() -> Redactor {
        Redactor {
            home: Vec::new(),
            words: Vec::new(),
            keep: KEEP_COMPONENTS.iter().map(|s| (*s).to_owned()).collect(),
            key: RandomState::new(),
        }
    }

    /// A redactor that knows this account's home folder and user name, read from the
    /// environment (`USERPROFILE` or `HOME`, `USERNAME` or `USER`). Bundles use it by
    /// default, so the user name is redacted where it appears alone, not only in paths.
    pub fn for_current_user() -> Redactor {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let mut r = Redactor::new();
        if let Some(home) = var("USERPROFILE").or_else(|| var("HOME")) {
            r = r.home(home);
        }
        if let Some(user) = var("USERNAME").or_else(|| var("USER")) {
            r = r.user(&user);
        }
        r
    }

    /// The user's home folder; any path inside it starts with `<home>`. Its last component
    /// (usually the user name) is also redacted where it appears alone. A root (`/`, `C:\`)
    /// is ignored: it would turn every path into `<home>`.
    pub fn home(mut self, path: impl AsRef<Path>) -> Redactor {
        let text = path.as_ref().to_string_lossy().into_owned();
        let comps: Vec<String> = components(&text).map(lower).collect();
        let root_only = comps.is_empty() || (comps.len() == 1 && comps[0].ends_with(':'));
        if root_only {
            return self;
        }
        self.home = comps;
        if let Some(user) = components(&text).last() {
            self = self.user(user);
        }
        self
    }

    /// Redacts a user or account name as `<user>`, and each word of it (`Andre Smith`,
    /// `andre.smith`): a path cut at a space leaves the rest of a name behind.
    pub fn user(mut self, name: &str) -> Redactor {
        self = self.secret(name, "<user>");
        for part in name.split([' ', '.', '_', '-']) {
            self = self.secret(part, "<user>");
        }
        self
    }

    /// Replaces `word` (case-insensitive) with `placeholder` everywhere, e.g. the computer
    /// name with `<host>`. Words shorter than 3 characters are ignored; shorter than
    /// 5 characters, only whole words are replaced (a user `ann` must not
    /// turn `channel` into `ch<user>el`).
    pub fn secret(mut self, word: &str, placeholder: &str) -> Redactor {
        let chars: Vec<char> = word.trim().chars().collect();
        if chars.len() >= 3 && !self.words.iter().any(|(w, _)| *w == chars) {
            self.words.push((chars, placeholder.to_owned()));
            // Longest first, so "Andre Smith" wins over "Andre".
            self.words.sort_by_key(|(w, _)| std::cmp::Reverse(w.len()));
        }
        self
    }

    /// Redacts `name` (a clip or file name the app knows, with or without extension)
    /// wherever it appears, with the same placeholder its path component gets.
    pub fn name(self, name: &str) -> Redactor {
        let placeholder = self.redact_component(name.trim());
        self.secret(name, &placeholder)
    }

    /// Several names at once; see [`Redactor::name`].
    pub fn names<'a>(mut self, names: impl IntoIterator<Item = &'a str>) -> Redactor {
        for n in names {
            self = self.name(n);
        }
        self
    }

    /// Keeps a path component as it is (an app folder name, say).
    pub fn keep(mut self, component: &str) -> Redactor {
        self.keep.insert(lower(component));
        self
    }

    /// The placeholder for one file or folder name: `<name-1a2b3c>`, plus the extension
    /// when it is a known media, data or app extension (`<name-1a2b3c>.mov`). Unknown
    /// "extensions" are hashed with the name (`andre.smith` says more than its type).
    pub fn redact_component(&self, name: &str) -> String {
        let (stem, ext) = match split_ext(name) {
            (stem, Some(ext)) if known_extension(ext) => (stem, Some(ext)),
            _ => (name, None),
        };
        let h = self.key.hash_one(lower(stem)) & 0xff_ffff;
        match ext {
            Some(ext) => format!("<name-{h:06x}>.{ext}"),
            None => format!("<name-{h:06x}>"),
        }
    }

    /// Redacts `text`. See the module docs.
    pub fn redact(&self, text: &str) -> String {
        let pass1 = self.redact_paths(text);
        let known = self.redact_words(&pass1, true);
        let pass2 = self.redact_media_names(&known);
        self.redact_words(&pass2, false)
    }

    fn keep_component(&self, c: &str) -> bool {
        if self.keep.contains(&lower(c)) {
            return true;
        }
        matches!(split_ext(c), (s, Some(e)) if !s.is_empty()
            && KEEP_EXTENSIONS.contains(&lower(e).as_str()))
    }

    // ---- pass 1: paths -------------------------------------------------------------------

    fn redact_paths(&self, text: &str) -> String {
        let chars: Vec<char> = text.chars().collect();
        let mut out = String::with_capacity(text.len());
        let mut i = 0;
        while i < chars.len() {
            if let Some(kind) = path_start(&chars, i)
                && let Some((end, redacted)) = self.redact_path(&chars, i, kind)
            {
                out.push_str(&redacted);
                i = end;
                continue;
            }
            out.push(chars[i]);
            i += 1;
        }
        out
    }

    /// Parses the path starting at `start` and returns where it ends and its redaction.
    fn redact_path(&self, c: &[char], start: usize, kind: Kind) -> Option<(usize, String)> {
        let quote = start
            .checked_sub(1)
            .map(|p| c[p])
            .filter(|q| matches!(*q, '"' | '\'' | '`'));
        // `(` in `(D:\Films)`: the first `)` that no name opened closes it.
        let bracket = start
            .checked_sub(1)
            .map(|p| c[p])
            .filter(|b| matches!(*b, '(' | '[' | '{'));
        let windows = kind != Kind::Unix && kind != Kind::Tilde;
        let is_sep = |ch: char| ch == '/' || (windows && ch == '\\');
        let mut i = start;
        // Prefix, copied as it is.
        let prefix: String = match kind {
            Kind::Drive => {
                i += 2;
                c[start..i].iter().collect()
            }
            Kind::Tilde => {
                i += 1;
                "~".to_owned()
            }
            Kind::Unc | Kind::Unix => String::new(),
        };
        let mut comps: Vec<(String, String)> = Vec::new(); // (separator before, component)
        let mut sep = String::new();
        loop {
            while i < c.len() && is_sep(c[i]) {
                sep.push(c[i]);
                i += 1;
            }
            let mut comp = String::new();
            let next_is_sep = |k: usize| c.get(k).is_some_and(|&ch| is_sep(ch));
            if kind == Kind::Unc
                && comps.is_empty()
                && i < c.len()
                && matches!(c[i], '?' | '.')
                && next_is_sep(i + 1)
            {
                // `\\?\` and `\\.\` prefixes.
                comp.push(c[i]);
                i += 1;
            } else if kind == Kind::Unc
                && comps.len() == 1
                && matches!(comps[0].1.as_str(), "?" | ".")
                && i + 1 < c.len()
                && c[i].is_ascii_alphabetic()
                && c[i + 1] == ':'
            {
                // The drive after `\\?\` is a component here.
                comp.extend(&c[i..i + 2]);
                i += 2;
            } else {
                let first = i;
                while i < c.len() {
                    let ch = c[i];
                    if is_sep(ch)
                        // (Quoted names can be longer: `{:?}` writes some letters as `\u{301}`.)
                        || (quote.is_none() && i - first >= LONGEST_NAME)
                        || (ends_path(c, i, quote, windows)
                            && !Self::punctuation_continues(c, i, quote, bracket, &comp))
                        || (ch == ':' && line_number(c, i) && names_a_file(&comp))
                        || (ch == ' ' && !self.space_continues(c, i, quote, windows, &comp))
                    {
                        break;
                    }
                    comp.push(ch);
                    i += 1;
                }
                // A trailing dot ends a sentence, not a name (but a folder's may end with one).
                while comp.ends_with('.') && comp != "." && comp != ".." && !next_is_sep(i) {
                    comp.pop();
                    i -= 1;
                }
            }
            if comp.is_empty() {
                break;
            }
            comps.push((std::mem::take(&mut sep), comp));
            if !next_is_sep(i) {
                break;
            }
        }
        if comps.is_empty() && prefix.is_empty() {
            return None;
        }
        let mut out = self.redact_components(&prefix, &comps, kind);
        out.push_str(&sep); // trailing separator
        Some((i, out))
    }

    fn redact_components(&self, prefix: &str, comps: &[(String, String)], kind: Kind) -> String {
        let names: Vec<String> = comps.iter().map(|(_, c)| lower(c)).collect();
        let verbatim = kind == Kind::Unc && names.first().is_some_and(|n| n == "?" || n == ".");
        // Components naming a server and share: always redacted.
        let host = match kind {
            Kind::Unc if !verbatim => 0..2,
            Kind::Unc if names.get(1).is_some_and(|n| n == "unc") => 2..4,
            _ => 0..0,
        };
        // Index of the first component below the root (`Users` in `C:\Users\…`).
        let root = match kind {
            Kind::Drive | Kind::Unix => Some(0),
            Kind::Unc if verbatim && names.get(1).is_some_and(|n| n.ends_with(':')) => Some(2),
            _ => None,
        };
        // The home folder, matched component by component, ignoring case and separators.
        let mut full: Vec<String> = Vec::new();
        if kind == Kind::Drive {
            full.push(lower(prefix));
        }
        if let Some(r) = root
            && kind == Kind::Unc
        {
            full.push(names[1].clone());
            full.extend(names[r..].iter().cloned());
        } else {
            full.extend(names.iter().cloned());
        }
        let home_len =
            (!self.home.is_empty() && full.starts_with(&self.home) && kind != Kind::Tilde)
                .then(|| self.home.len() - usize::from(kind == Kind::Drive));
        let mut out = String::new();
        let first = match home_len {
            Some(n) if kind == Kind::Unc && root.is_some() => {
                // `\\?\C:\home…`: keep the verbatim prefix.
                out.push_str(&comps[0].0);
                out.push_str(&comps[0].1);
                out.push_str(&comps[1].0);
                out.push_str("<home>");
                n + 1
            }
            Some(n) => {
                if kind != Kind::Drive {
                    out.push_str(&comps[0].0);
                }
                out.push_str("<home>");
                n
            }
            None => {
                out.push_str(prefix);
                0
            }
        };
        for (k, (sep, comp)) in comps.iter().enumerate().skip(first) {
            out.push_str(sep);
            let after_users =
                root.is_some_and(|r| k == r + 1 && matches!(names[r].as_str(), "users" | "home"));
            if host.contains(&k) {
                out.push_str(&self.redact_component(comp));
            } else if after_users {
                out.push_str("<user>");
            } else if self.keep_component(comp)
                || (verbatim && k == 0)
                || (verbatim && k == 1 && comp.ends_with(':'))
            {
                out.push_str(comp);
            } else {
                out.push_str(&self.redact_component(comp));
            }
        }
        out
    }

    /// Whether a space at `i` is part of the current component `comp`. Inside quotes, always.
    /// Otherwise a name goes on until it ends like a file's (`my clip.mov`) or the path visibly
    /// ends: names of several words are common, and swallowing the words after a folder costs
    /// less than showing half of its name. After a file name, a separator among the next words
    /// still means that it was a folder's.
    fn space_continues(
        &self,
        c: &[char],
        i: usize,
        quote: Option<char>,
        windows: bool,
        comp: &str,
    ) -> bool {
        if quote.is_some() {
            return true;
        }
        let is_sep = |ch: char| ch == '/' || (windows && ch == '\\');
        let next_word = |mut j: usize| {
            while c.get(j) == Some(&' ') {
                j += 1;
            }
            (j < c.len() && path_start(c, j).is_none()).then_some(j)
        };
        if !names_a_file(comp) {
            return next_word(i).is_some_and(|j| !c[j].is_control());
        }
        let mut j = i;
        for _ in 0..8 {
            let Some(begin) = next_word(j) else {
                return false;
            };
            j = begin;
            while j < c.len() && c[j] != ' ' && !is_sep(c[j]) && !ends_path(c, j, None, windows) {
                j += 1;
            }
            if j < c.len() && is_sep(c[j]) {
                return true;
            }
            if c.get(j) != Some(&' ') {
                return false;
            }
        }
        false
    }

    /// Whether punctuation at `i` that would end the path belongs to the name instead
    /// (`Trip, day 2.mov`, `Weber (Berlin) cut`): it closes a bracket the name opened, or words
    /// follow it, and the name doesn't end like a file's yet. `bracket` is one right before the
    /// path.
    fn punctuation_continues(
        c: &[char],
        i: usize,
        quote: Option<char>,
        bracket: Option<char>,
        comp: &str,
    ) -> bool {
        if quote.is_some() || names_a_file(comp) {
            return false;
        }
        let open = match c[i] {
            ')' => Some('('),
            ']' => Some('['),
            '}' => Some('{'),
            ',' | ';' | '\'' | '!' | '?' => None,
            _ => return false,
        };
        if let Some(open) = open {
            let count = |ch: char| comp.matches(ch).count();
            if count(open) > count(c[i]) {
                return true;
            }
            if bracket == Some(open) {
                return false;
            }
        }
        let word = (i + 1..c.len()).find(|&k| c[k] != ' ');
        c.get(i + 1) == Some(&' ')
            && word.is_some_and(|k| !c[k].is_control() && path_start(c, k).is_none())
    }

    // ---- pass 2: media file names --------------------------------------------------------

    fn redact_media_names(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut token = String::new();
        let flush = |token: &mut String, out: &mut String| {
            if !token.is_empty() {
                out.push_str(&self.redact_media_token(token));
                token.clear();
            }
        };
        for ch in text.chars() {
            if between_names(ch) {
                flush(&mut token, &mut out);
                out.push(ch);
            } else {
                token.push(ch);
            }
        }
        flush(&mut token, &mut out);
        out
    }

    fn redact_media_token(&self, token: &str) -> String {
        let core = token.trim_end_matches(['.', ':', '!', '?']);
        let rest = &token[core.len()..];
        // `<name-…>` placeholders were split at `<`/`>` already. A relative path ending in a
        // media file (`Day 1/C0075.MP4`) has every unknown component redacted.
        let last = core.rsplit(['/', '\\']).next().unwrap_or(core);
        match split_ext(last) {
            (stem, Some(ext))
                if !stem.is_empty() && MEDIA_EXTENSIONS.contains(&lower(ext).as_str()) => {}
            _ => return token.to_owned(),
        }
        let mut out = String::with_capacity(token.len());
        let mut comp = String::new();
        let emit = |comp: &mut String, out: &mut String| {
            if !comp.is_empty() {
                if self.keep_component(comp) {
                    out.push_str(comp);
                } else {
                    out.push_str(&self.redact_component(comp));
                }
                comp.clear();
            }
        };
        for ch in core.chars() {
            if ch == '/' || ch == '\\' {
                emit(&mut comp, &mut out);
                out.push(ch);
            } else {
                comp.push(ch);
            }
        }
        emit(&mut comp, &mut out);
        out.push_str(rest);
        out
    }

    // ---- pass 3: registered words --------------------------------------------------------

    /// With `files`, only whole names of media files (registered with their extension or not):
    /// the pass over media file names would replace their last word alone, and the rest would
    /// stay.
    fn redact_words(&self, text: &str, files: bool) -> String {
        if self.words.is_empty() {
            return text.to_owned();
        }
        let chars: Vec<char> = text.chars().collect();
        let mut out = String::with_capacity(text.len());
        let mut i = 0;
        'outer: while i < chars.len() {
            for (word, placeholder) in &self.words {
                let whole = |k: usize| chars.get(k).is_none_or(|ch| !ch.is_alphanumeric());
                if starts_with_ci(&chars[i..], word)
                    && (!files || file_name_at(&chars, i, word))
                    && (word.len() >= WHOLE_WORD_BELOW
                        || (i.checked_sub(1).is_none_or(whole) && whole(i + word.len())))
                {
                    out.push_str(placeholder);
                    i += word.len();
                    continue 'outer;
                }
            }
            out.push(chars[i]);
            i += 1;
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Drive,
    Unc,
    Unix,
    Tilde,
}

fn boundary_before(c: &[char], i: usize) -> bool {
    i == 0 || !(c[i - 1].is_alphanumeric() || c[i - 1] == '_')
}

/// Whether a path starts at `i`, and which kind.
fn path_start(c: &[char], i: usize) -> Option<Kind> {
    let at = |k: usize| c.get(k).copied();
    let name_char = |ch: Option<char>| {
        ch.is_some_and(|ch| !ch.is_whitespace() && !"\"'`<>|*:,;)]}".contains(ch))
    };
    let ch = c[i];
    if ch.is_ascii_alphabetic()
        && at(i + 1) == Some(':')
        && matches!(at(i + 2), Some('\\' | '/'))
        && boundary_before(c, i)
    {
        return Some(Kind::Drive);
    }
    if ch == '\\' && at(i + 1) == Some('\\') && (i == 0 || c[i - 1] != '\\') {
        let mut j = i;
        while at(j) == Some('\\') {
            j += 1;
        }
        let before_ok = i == 0 || (!c[i - 1].is_alphanumeric() && c[i - 1] != ':');
        if before_ok && name_char(at(j)) {
            return Some(Kind::Unc);
        }
    }
    if ch == '~' && at(i + 1) == Some('/') && boundary_before(c, i) {
        return Some(Kind::Tilde);
    }
    if ch == '/' {
        // `key:/path` too, and the path of a `file:` URL (`file:///home/…`,
        // `file://server/share/…`); `https://host/…` stays, as its slashes follow `:/`.
        let file_url = |n: usize| {
            i >= n && {
                let before: String = c[i - n..i].iter().collect();
                before.eq_ignore_ascii_case(&"file://"[..n])
            }
        };
        let before_ok = i == 0
            || c[i - 1].is_whitespace()
            || matches!(
                c[i - 1],
                '"' | '\'' | '`' | '(' | '[' | '{' | '=' | ',' | ';' | ':'
            )
            || file_url(6)
            || file_url(7);
        // `file:///C:/…` is left to the drive path that starts after the slash.
        let drive_next =
            at(i + 1).is_some_and(|ch| ch.is_ascii_alphabetic()) && at(i + 2) == Some(':');
        if before_ok && at(i + 1) != Some('/') && !drive_next && name_char(at(i + 1)) {
            return Some(Kind::Unix);
        }
    }
    None
}

/// Whether the character at `i` ends a path (outside a separator).
fn ends_path(c: &[char], i: usize, quote: Option<char>, windows: bool) -> bool {
    let ch = c[i];
    let next = c.get(i + 1);
    let word_over = next.is_none_or(|n| !n.is_alphanumeric());
    if ch.is_control() || ch == '"' {
        return true;
    }
    if Some(ch) == quote {
        // An apostrophe (`'/films/Anna's trip.mov'`) isn't the quote's end.
        return ch != '\'' || word_over;
    }
    if windows && matches!(ch, '<' | '>' | '|' | '*' | ':' | '?') {
        return true;
    }
    if quote.is_some() {
        return false;
    }
    // Punctuation that usually follows a path in prose: ends it when followed by a space or
    // the end ("(see /a/b)", "/a/b: error", "C:\a, then").
    if matches!(
        ch,
        ',' | ';' | ')' | ']' | '}' | '>' | ':' | '\'' | '!' | '?'
    ) {
        return next.is_none_or(|n| n.is_whitespace() || matches!(*n, '"' | '\'' | ')' | ','));
    }
    false
}

/// Whether a line number follows the colon at `i` (`/src/div.rs:866:9`).
fn line_number(c: &[char], i: usize) -> bool {
    let digits = c[i + 1..]
        .iter()
        .take_while(|ch| ch.is_ascii_digit())
        .count();
    digits > 0 && c.get(i + 1 + digits).is_none_or(|ch| !ch.is_alphanumeric())
}

fn components(path: &str) -> impl Iterator<Item = &str> {
    path.split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != "?")
}

fn lower(s: &str) -> String {
    s.to_lowercase()
}

/// Extensions kept on placeholders.
fn known_extension(ext: &str) -> bool {
    let ext = lower(ext);
    MEDIA_EXTENSIONS.contains(&ext.as_str())
        || KEEP_EXTENSIONS.contains(&ext.as_str())
        || DATA_EXTENSIONS.contains(&ext.as_str())
}

/// `("clip", Some("mov"))` for `clip.mov`; extensions are 1–8 ASCII alphanumerics.
fn split_ext(name: &str) -> (&str, Option<&str>) {
    match name.rfind('.') {
        Some(dot) if dot > 0 => {
            let ext = &name[dot + 1..];
            if (1..=8).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric()) {
                (&name[..dot], Some(ext))
            } else {
                (name, None)
            }
        }
        _ => (name, None),
    }
}

/// Whether `ch` separates words when looking for media file names in text.
fn between_names(ch: char) -> bool {
    ch.is_whitespace() || "\"'`()[]{}<>,;=|*".contains(ch)
}

/// Whether `word`, found at `i`, is a whole media file name there, with its extension or before it.
fn file_name_at(c: &[char], i: usize, word: &[char]) -> bool {
    let begins = |ch: char| between_names(ch) || matches!(ch, ':' | '“' | '‘' | '„' | '«');
    if !i.checked_sub(1).is_none_or(|k| begins(c[k])) {
        return false;
    }
    let media = |ext: &[char]| {
        let ext = lower(&String::from_iter(ext));
        MEDIA_EXTENSIONS.contains(&ext.as_str())
    };
    let after = c.get(i + word.len()..).unwrap_or_default();
    let letters = |s: &[char]| s.iter().take_while(|ch| ch.is_alphanumeric()).count();
    match word.iter().rposition(|ch| *ch == '.') {
        Some(dot) if media(&word[dot + 1..]) => letters(after) == 0,
        _ => after.first() == Some(&'.') && media(&after[1..=letters(&after[1..])]),
    }
}

/// Whether `name` ends like a file's: with a known extension, whatever punctuation follows.
fn names_a_file(name: &str) -> bool {
    let name = name.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}', '\'']);
    split_ext(name).1.is_some_and(known_extension)
}

fn starts_with_ci(text: &[char], word: &[char]) -> bool {
    text.len() >= word.len()
        && text
            .iter()
            .zip(word)
            .all(|(a, b)| a == b || a.to_lowercase().eq(b.to_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r() -> Redactor {
        Redactor::new()
    }

    fn assert_clean(out: &str, secrets: &[&str]) {
        for s in secrets {
            assert!(
                !out.to_lowercase().contains(&s.to_lowercase()),
                "{s:?} leaked in {out:?}"
            );
        }
    }

    #[test]
    fn windows_profile_paths() {
        let red = r();
        let out = red.redact(r"opened C:\Users\andre\Videos\Rome Trip\C0075.MP4 fine");
        assert!(
            out.starts_with(r"opened C:\Users\<user>\Videos\<name-"),
            "{out}"
        );
        assert!(out.ends_with(".MP4 fine"), "{out}");
        assert_clean(&out, &["andre", "Rome", "Trip", "C0075"]);
    }

    #[test]
    fn explicit_home_becomes_home_placeholder() {
        let red = r().home(r"D:\Profiles\andre.smith");
        let out =
            red.redact(r#"saving "D:\Profiles\andre.smith\AppData\Local\Framecut\settings.json""#);
        assert!(
            out.starts_with(r#"saving "<home>\AppData\Local\Framecut\<name-"#),
            "{out}"
        );
        assert!(out.ends_with(r#".json""#), "{out}");
        assert_clean(&out, &["andre", "Profiles"]);
        // The user name alone is redacted too.
        let out = red.redact("user andre.smith logged in");
        assert_eq!(out, "user <user> logged in");
    }

    #[test]
    fn debug_escaped_paths() {
        let red = r();
        let out =
            red.redact(r#"Os { code: 2 } path: "C:\\Users\\Andrè\\Desktop\\día 1\\toma 3.mov""#);
        assert!(
            out.contains(r#""C:\\Users\\<user>\\Desktop\\<name-"#),
            "{out}"
        );
        assert!(out.ends_with(r#".mov""#), "{out}");
        assert_clean(&out, &["Andrè", "día", "toma"]);
    }

    #[test]
    fn forward_slash_windows_paths_and_app_files_stay_readable() {
        let red = r();
        let out = red.redact("log C:/Users/bob/AppData/Local/Framecut/logs/framecut.1.log ok");
        assert_eq!(
            out,
            "log C:/Users/<user>/AppData/Local/Framecut/logs/framecut.1.log ok"
        );
        let out = red.redact(r"loaded C:\Program Files\Framecut\avcodec-61.dll");
        assert_eq!(out, r"loaded C:\Program Files\Framecut\avcodec-61.dll");
    }

    #[test]
    fn unc_and_verbatim_paths() {
        let red = r();
        let out = red.redact(r"reading \\nas-andre\footage\Wedding Smith\A001.mxf: denied");
        assert!(out.starts_with(r"reading \\<name-"), "{out}");
        assert!(out.ends_with(".mxf: denied"), "{out}");
        assert_clean(&out, &["nas-andre", "footage", "Wedding", "Smith", "A001"]);

        let out = red.redact(r"\\?\C:\Users\andre\Movies\x.mov");
        assert!(
            out.starts_with(r"\\?\C:\Users\<user>\Movies\<name-"),
            "{out}"
        );
        assert_clean(&out, &["andre", r"\x.mov"]);

        let out = red.redact(r"\\?\UNC\server\share\clip.mov");
        assert!(out.starts_with(r"\\?\UNC\<name-"), "{out}");
        assert_clean(&out, &["server", "share", "clip"]);
    }

    #[test]
    fn unix_paths() {
        let red = r();
        let out = red.redact("cannot open /home/andre/Projects/Ünïcode 映画/cut.framecut: gone");
        assert!(out.starts_with("cannot open /home/<user>/<name-"), "{out}");
        assert!(out.ends_with(".framecut: gone"), "{out}");
        assert_clean(&out, &["andre", "Projects", "Ünïcode", "映画", "cut."]);

        let out = red.redact("(see /Users/ann/Movies/clip.mov)");
        assert!(out.starts_with("(see /Users/<user>/Movies/<name-"), "{out}");
        assert!(out.ends_with(".mov)"), "{out}");

        let out = red.redact("proxy ~/Footage/a.mov");
        assert!(out.starts_with("proxy ~/<name-"), "{out}");
        assert_clean(&out, &["Footage"]);
    }

    #[test]
    fn home_on_unix() {
        let red = r().home("/var/lib/andre");
        let out = red.redact("/var/lib/andre/.config/framecut/settings.json");
        assert!(out.starts_with("/<home>/.config/framecut/<name-"), "{out}");
    }

    #[test]
    fn things_that_are_not_paths_are_left_alone() {
        let red = r();
        for s in [
            "24/1 fps",
            "and/or",
            "https://example.com/a/b",
            "ratio 16:9",
            "time 00:01:02",
            "hw:d3d11va",
            "a // comment",
            "Rec.709",
            "src\\main.rs:12:5",
        ] {
            assert_eq!(red.redact(s), s);
        }
    }

    #[test]
    fn sentence_punctuation_after_paths_survives() {
        let red = r();
        let out = red.redact(r"saved to C:\Users\x\Desktop\out.mp4. Done");
        assert!(out.ends_with(".mp4. Done"), "{out}");
        let out = red.redact("files /tmp/a.mov, /tmp/b.mov; done");
        assert!(out.contains(".mov, /tmp/<name-"), "{out}");
        assert!(out.ends_with(".mov; done"), "{out}");
    }

    #[test]
    fn two_paths_on_one_line_with_spaces() {
        let red = r();
        let out = red.redact(r"copied C:\Shoot Day\a.mov to D:\Edit Bay\b.mov now");
        assert_clean(&out, &["Shoot", "Day", "a.mov", "Edit", "Bay", "b.mov"]);
        assert!(out.contains(" to D:"), "{out}");
        assert!(out.ends_with(" now"), "{out}");
    }

    #[test]
    fn names_of_several_words_go_whole() {
        let red = r();
        let secrets = [
            "anna", "tom", "wedding", "smith", "party", "rome", "weber", "berlin", "day 2",
        ];
        for (line, end) in [
            (
                r"opened D:\Films\Anna and Tom wedding.framecut (1234 bytes)",
                ".framecut (1234 bytes)",
            ),
            (
                r"cannot read D:\Films\Anna Smith's birthday party.mp4: Invalid data",
                ".mp4: Invalid data",
            ),
            (
                r"cannot write to E:\Wedding Anna Smith: Access is denied. (os error 5)",
                ">: Access is denied. (os error 5)",
            ),
            (r"The disk is full (E:\Wedding Anna Smith)", ">)"),
            (
                r"cannot write to E:\Wedding (Berlin) Smith & Co.\day 2: denied",
                ">: denied",
            ),
            (
                r"D:\Films\Trip to Rome, day 2, with Anna.mov is a proxy without its original",
                ".mov is a proxy without its original",
            ),
            (
                r"D:\Films\Dr. Weber (Berlin) and Anna.Smith final cut.mov ends early",
                ".mov ends early",
            ),
            (r"moved E:\Wedding Anna Smith to D:\Rome", r" D:\<name->"),
            (
                "gone: /media/usb/the very long name of a folder about Anna and Tom/a b c.mov",
                ".mov",
            ),
            (
                "first C:\\Films\\Anna and Tom\nsecond line",
                "\nsecond line",
            ),
        ] {
            let out = red.redact(line);
            assert_clean(&out, &secrets);
            let end = end.trim_end_matches("<name->");
            assert!(out.contains(end), "{out}");
        }
    }

    #[test]
    fn quoted_paths_keep_their_spaces() {
        let red = r();
        let out = red.redact("'/srv/my footage/the end' and more");
        assert_clean(&out, &["my footage", "the end", "footage"]);
        assert!(out.ends_with("' and more"), "{out}");
    }

    #[test]
    fn odd_names_go_whole() {
        let red = r();
        let secrets = ["anna", "tom", "o'hara", "rome", "weber", "day"];
        for (line, end) in [
            // Folders with punctuation, and no file after them.
            (r"cannot write to E:\Weber, Anna: denied", ">: denied"),
            (r"The disk is full (E:\Rome! Anna & Tom)", ">)"),
            (r"caches: E:\Day 1) Rome\Anna; Tom", ">"),
            (
                "cannot open /films/Rome? Anna/Tom.mov: denied",
                ".mov: denied",
            ),
            // Quotes, with an apostrophe or punctuation in the name.
            (
                "no preview: '/films/Anna O'Hara, Rome.mov' failed",
                ".mov' failed",
            ),
            (
                r#"Io { path: "D:\\Rome, Anna! Tom\\day 2", error: 5 }"#,
                r#">", error: 5 }"#,
            ),
        ] {
            let out = red.redact(line);
            assert_clean(&out, &secrets);
            assert!(out.ends_with(end), "{out}");
        }
    }

    #[test]
    fn what_follows_a_source_line_stays() {
        let red = r();
        for path in [
            "/rustc/4a4ef4/library/core/src/option.rs",
            r"C:\b\src\option.rs",
        ] {
            let out = red.redact(&format!("panic at {path}:2178:5 · build dev · session 17"));
            assert!(
                out.ends_with("option.rs:2178:5 · build dev · session 17"),
                "{out}"
            );
        }
    }

    #[test]
    fn a_name_ends_somewhere() {
        // A very long line: what follows the longest possible name stays, and it takes no time.
        let start = std::time::Instant::now();
        for words in ["word ", "a) (b, c "] {
            let line = format!("D:\\Films\\{}the end", words.repeat(20_000));
            assert!(r().redact(&line).ends_with("the end"), "{words}");
        }
        assert!(start.elapsed().as_secs() < 10, "{:?}", start.elapsed());
    }

    #[test]
    fn registered_file_names_of_several_words() {
        let red = r().names(["Trip to Rome, day 2.mov", "Anna and Tom"]);
        for (line, expected) in [
            (
                "copied Trip to Rome, day 2.mov twice",
                "copied <>.mov twice",
            ),
            ("“trip to rome, day 2.MOV” is gone", "“<>.MOV” is gone"),
            (
                "exporting Anna and Tom.mp4 failed",
                "exporting <>.mp4 failed",
            ),
            ("exporting Anna and Tom failed", "exporting <> failed"),
        ] {
            let out = red.redact(line);
            let mut parts = out.split("<name-");
            let mut shape = parts.next().unwrap().to_owned();
            for p in parts {
                shape.push_str("<>");
                shape.push_str(p.split_once('>').unwrap().1);
            }
            assert_eq!(shape.to_lowercase(), expected.to_lowercase(), "{out}");
        }
        // The same placeholder as in a path.
        let path = red.redact("/films/Anna and Tom.mp4");
        let bare = red.redact("Anna and Tom.mp4");
        assert!(path.ends_with(&bare), "{path} vs {bare}");
    }

    #[test]
    fn standalone_media_names() {
        let red = r();
        let out = red.redact("decoding C0075.MP4 (source=Beach Day.mov) took 3 ms");
        assert_clean(&out, &["C0075", "Day.mov"]);
        assert!(
            out.contains("<name-") && out.contains(".MP4 (source="),
            "{out}"
        );
        // Not media: kept.
        assert_eq!(red.redact("probe.rs failed"), "probe.rs failed");
    }

    #[test]
    fn placeholders_are_stable_and_case_insensitive() {
        let red = r();
        let a = red.redact(r"C:\Media\Clip.MOV");
        let b = red.redact("/media/x/clip.mov");
        let ph_a = &a[a.find("<name-").unwrap()..];
        let ph_b = &b[b.rfind("<name-").unwrap()..];
        assert_eq!(ph_a.to_lowercase(), ph_b.to_lowercase());
        // A fresh redactor gives different placeholders (keyed per report).
        let other = Redactor::new().redact(r"C:\Media\Clip.MOV");
        assert_ne!(a, other);
    }

    #[test]
    fn registered_names_and_secrets() {
        let red = r()
            .secret("ANDRE-LAPTOP", "<host>")
            .names(["Interview Maria", "Sunset"]);
        let out = red.redact("host andre-laptop: clip 'interview maria' and SUNSET at 2s");
        assert_clean(&out, &["laptop", "maria", "sunset"]);
        assert!(out.starts_with("host <host>: clip '<name-"), "{out}");
        // A registered name gives the same placeholder as its path component.
        let p = red.redact("/x/Sunset");
        let w = red.redact("Sunset");
        assert!(p.ends_with(&w), "{p} vs {w}");
    }

    #[test]
    fn json_keeps_its_shape() {
        let red = r();
        let json = r#"{"source":"C:\\Users\\andre\\Videos\\C0075.MP4","late_ms":1.5}"#;
        let out = red.redact(json);
        assert!(
            out.starts_with(r#"{"source":"C:\\Users\\<user>\\Videos\\<name-"#),
            "{out}"
        );
        assert!(out.ends_with(r#".MP4","late_ms":1.5}"#), "{out}");
    }

    #[test]
    fn file_urls_and_key_paths() {
        let red = r();
        let out = red.redact("open file:///home/andre/Notes/plan.json failed");
        assert!(out.starts_with("open file:///home/<user>/<name-"), "{out}");
        assert!(out.ends_with(".json failed"), "{out}");
        assert_clean(&out, &["andre", "Notes", "plan"]);
        let out = red.redact("FILE://nas-andre/footage/x.json");
        assert!(out.starts_with("FILE://<name-"), "{out}");
        assert_clean(&out, &["nas-andre", "footage"]);
        let out = red.redact("file:///C:/Users/andre%20s/Docs/a.json");
        assert!(out.starts_with("file:///C:/Users/<user>/<name-"), "{out}");
        assert_clean(&out, &["andre", "Docs"]);
        let out = red.redact("config:/home/andre/x.toml");
        assert!(out.starts_with("config:/home/<user>/<name-"), "{out}");
        assert_eq!(
            red.redact("see https://example.com/a/b"),
            "see https://example.com/a/b"
        );
    }

    #[test]
    fn user_names_alone_and_in_parts() {
        let red = r().home(r"C:\Users\Andre Smith");
        // A path cut at the space leaves the surname: it is redacted on its own.
        let out = red.redact(r"home is C:\Users\Andre Smith");
        assert_clean(&out, &["andre", "smith"]);
        assert_eq!(
            red.redact("signed in as andre smith; SMITH ok"),
            "signed in as <user>; <user> ok"
        );
        // Short names are replaced as whole words only.
        let red = r().user("ann");
        assert_eq!(
            red.redact("channel ann: Ann's clip"),
            "channel <user>: <user>'s clip"
        );
        // A root is no home: it would swallow every path.
        for root in [r"C:\", "/"] {
            let red = r().home(root);
            assert_eq!(
                red.redact(r"C:\Program Files\Framecut\x.dll"),
                r"C:\Program Files\Framecut\x.dll"
            );
        }
    }

    #[test]
    fn the_default_knows_the_current_user() {
        let red = Redactor::for_current_user();
        let user = std::env::var("USERNAME").or_else(|_| std::env::var("USER"));
        if let Ok(user) = user
            && user.trim().chars().count() >= 3
        {
            let out = red.redact(&format!("user {user} signed in"));
            assert!(!out.contains(user.trim()), "{out}");
        }
    }
}
