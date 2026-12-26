//! The `password-assignment` detector (#1186): the value given to a password or token name by
//! `:`, `=`, `:=`, `=>` or a command-line flag. The rule in words, its measured rate and what it
//! leaves out by choice are in `docs/reference/redaction.md`; knowledge-base ports it from there,
//! and the shared fixture's `assign-` cases pin each clause.
//!
//! Digits, letter case and the characters of a name are ASCII, and lengths count characters, so
//! the two engines need no Unicode table but `White_Space`.

/// A longer value is not read: it bounds every scan, so `password=password=…` stays linear.
const MAX_VALUE: usize = 512;
/// How far a scan reads: the longest value, and what may be cut from its end.
const MAX_SCAN: usize = MAX_VALUE + 8;

const SYMBOLS: &str = "!@#$%^&*+?~";

/// Any of these where a word starts makes the value a placeholder; `redacted` keeps every rule's
/// own placeholder out, so a scrub settles.
const PLACEHOLDERS: &[&str] = &[
    "your",
    "votre",
    "change",
    "example",
    "exemple",
    "placeholder",
    "replace",
    "todo",
    "redacted",
];

/// A value that is one of these says what the value is, or that there is none.
const NOT_A_VALUE: &[&str] = &[
    "true",
    "false",
    "null",
    "none",
    "undefined",
    "required",
    "optional",
    "string",
    "text",
    "boolean",
    "number",
    "integer",
    "unknown",
    "hidden",
    "disabled",
    "enabled",
    "empty",
    "prompt",
    "sha256",
    "sha512",
    "bcrypt",
    "scrypt",
    "argon2id",
    "pbkdf2",
];

/// A value that names a key itself: a variable, a label, a path to the secret.
const KEYS_IN_VALUE: &[&str] = &["passw", "secret", "token", "de passe"];

/// What a name says its value is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Name {
    Password,
    Passphrase,
    /// `pass`: a password in the environment form, else as doubtful as a token.
    Pass,
    Token,
}

/// How a value is written after its name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Form {
    /// `NAME=value`: an upper-case name and nothing around the `=`.
    Env {
        quoted: bool,
    },
    Quoted,
    /// `--name value` or `--name=value`.
    Flag,
    Bare,
}

/// The value spans of the text's password and token assignments, in order.
pub(super) fn detect(text: &str) -> Vec<(usize, usize)> {
    let b = text.as_bytes();
    let mut found: Vec<(usize, usize)> = Vec::new();
    let mut pos = 0;
    while pos < b.len() {
        if !is_name_byte(b[pos]) {
            pos += 1;
            continue;
        }
        let start = pos;
        while pos < b.len() && is_name_byte(b[pos]) {
            pos += 1;
        }
        if found.last().is_some_and(|&(_, end)| start < end)
            || text[..start].ends_with("[REDACTED:")
        {
            continue;
        }
        if let Some(name) = classify(text, start, pos)
            && let Some((from, to, form)) = value(text, start, pos)
            && is_secret(&text[from..to], name, form)
        {
            found.push((from, to));
        }
    }
    found
}

/// Whether a JSON string under `key` is a password or a token: `value` read as a quoted value.
pub(super) fn is_secret_member(key: &str, value: &str) -> bool {
    let start = key
        .bytes()
        .rposition(|b| !is_name_byte(b))
        .map_or(0, |i| i + 1);
    classify(key, start, key.len()).is_some_and(|name| is_secret(value, name, Form::Quoted))
}

const fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

// ── Names ────────────────────────────────────────────────────────────────────

/// The name `text[start..end]`, read by its last word.
fn classify(text: &str, start: usize, end: usize) -> Option<Name> {
    let run = &text[start..end];
    let run = run.trim_end_matches(|c: char| c.is_ascii_digit() || matches!(c, '_' | '-'));
    let (rest, last) = split_last_word(run)?;
    let is = |word: &str| last.eq_ignore_ascii_case(word);
    if is("passphrase") {
        return Some(Name::Passphrase);
    }
    if is("pwd") || is("mdp") || ends_with(last, "password") || ends_with(last, "passwd") {
        return Some(Name::Password);
    }
    if is("pass") || is("sshpass") {
        return Some(Name::Pass);
    }
    if is("token") || is("secret") || is("apikey") {
        return Some(Name::Token);
    }
    // `API key`, `mot de passe`: the words before the last one may stand before the run.
    let before = |n: usize| word_before(text, start, rest, n);
    if is("key") {
        return before(1)
            .is_some_and(|w| {
                ["api", "secret", "access"]
                    .iter()
                    .any(|k| w.eq_ignore_ascii_case(k))
            })
            .then_some(Name::Token);
    }
    (is("passe")
        && before(1).is_some_and(|w| w.eq_ignore_ascii_case("de"))
        && before(2).is_some_and(|w| w.eq_ignore_ascii_case("mot")))
    .then_some(Name::Password)
}

/// The `n`th word before a run's last one: in `rest`, the run without it, else before the run,
/// each a space away.
fn word_before<'a>(text: &'a str, start: usize, rest: &'a str, n: usize) -> Option<&'a str> {
    let mut rest = rest;
    let mut outside = &text[..start];
    let mut word = None;
    for _ in 0..n {
        word = if let Some((before, last)) = split_last_word(rest) {
            rest = before;
            Some(last)
        } else if !rest.is_empty() {
            None // `--key`: nothing joins it to the word before
        } else {
            outside = outside.strip_suffix(' ')?;
            let from = outside
                .bytes()
                .rposition(|b| !b.is_ascii_alphabetic())
                .map_or(0, |i| i + 1);
            let last = &outside[from..];
            outside = &outside[..from];
            (!last.is_empty()).then_some(last)
        };
    }
    word
}

/// The last word of a run and what is before it. A word is upper-case letters that no lower-case
/// one follows (`API` in `APIToken`), lower-case letters with at most one upper-case before
/// them, or digits; `_` and `-` separate.
fn split_last_word(run: &str) -> Option<(&str, &str)> {
    let run = run.trim_end_matches(['_', '-']);
    let b = run.as_bytes();
    let last = *b.last()?;
    let back = |same: fn(&u8) -> bool| b.iter().rposition(|c| !same(c)).map_or(0, |i| i + 1);
    let from = if last.is_ascii_lowercase() {
        let from = back(u8::is_ascii_lowercase);
        from - usize::from(from > 0 && b[from - 1].is_ascii_uppercase())
    } else if last.is_ascii_uppercase() {
        back(u8::is_ascii_uppercase)
    } else {
        back(u8::is_ascii_digit)
    };
    Some((&run[..from], &run[from..]))
}

fn ends_with(word: &str, tail: &str) -> bool {
    word.len() >= tail.len() && word[word.len() - tail.len()..].eq_ignore_ascii_case(tail)
}

// ── Values ───────────────────────────────────────────────────────────────────

/// White space between a name, its separator and its value: French typography puts a no-break
/// space before a colon.
fn skip_blanks(text: &str, from: usize) -> usize {
    let blank = |c: char| matches!(c, ' ' | '\t' | '\u{a0}' | '\u{202f}');
    text.len() - text[from..].trim_start_matches(blank).len()
}

/// The span and form of the value assigned to the name `text[start..end]`, if one is.
fn value(text: &str, start: usize, end: usize) -> Option<(usize, usize, Form)> {
    let b = text.as_bytes();
    let run = &text[start..end];
    let mut at = end;
    while matches!(b.get(at), Some(b'\\' | b'"' | b'\'' | b'`' | b'*' | b']')) {
        at += 1;
    }
    let closers = &text[end..at];
    let glued = at == end;
    let after = skip_blanks(text, at);
    let rest = &text[after..];
    let flag = run.starts_with("--");
    let (mut from, assigned) = if rest.starts_with(":=") || rest.starts_with("=>") {
        (after + 2, false)
    } else if rest.starts_with("==") || rest.starts_with("::") {
        return None;
    } else if rest.starts_with(['=', ':']) {
        (after + 1, rest.starts_with('='))
    } else if flag && glued && after > at {
        (after, false)
    } else {
        return None;
    };
    let env = assigned
        && glued
        && after == at
        && skip_blanks(text, from) == from
        && !run.bytes().any(|c| c.is_ascii_lowercase());
    // Markdown: `**Password:** value`.
    if text[from..].starts_with("**") && matches!(b.get(from + 2), Some(b' ' | b'\t')) {
        from += 2;
    }
    from = skip_blanks(text, from);
    let mut open = from;
    while b.get(open) == Some(&b'\\') {
        open += 1;
    }
    if let Some(&quote @ (b'"' | b'\'' | b'`')) = b.get(open) {
        let to = closing_quote(b, open + 1, quote, open - from)?;
        let form = match (quote, env) {
            (b'`', true) => return None, // a command's output
            (b'`', false) => Form::Bare,
            (_, true) => Form::Env { quoted: true },
            (_, false) => Form::Quoted,
        };
        return Some((open + 1, to, form));
    }
    if closers.contains(['"', '\'']) {
        return None; // `"password": 864000`: JSON, where only a string is text
    }
    let form = if env {
        Form::Env { quoted: false }
    } else if flag {
        Form::Flag
    } else {
        Form::Bare
    };
    Some((from, unquoted_end(text, from), form))
}

/// The start of the closing quote's escape: the same quote after as many backslashes.
fn closing_quote(b: &[u8], from: usize, quote: u8, escapes: usize) -> Option<usize> {
    let mut run = 0;
    // Bytes, not characters: up to four a character.
    for (i, &c) in b.iter().enumerate().skip(from).take(4 * MAX_SCAN) {
        if c == b'\n' {
            return None;
        }
        if c == quote && run == escapes {
            return Some(i - escapes);
        }
        run = if c == b'\\' { run + 1 } else { 0 };
    }
    None
}

/// Where an unquoted value ends: at white space, a quote or a backslash, or before a delimiter
/// and a new assignment, without trailing punctuation.
fn unquoted_end(text: &str, from: usize) -> usize {
    let mut end = text.len();
    for (i, c) in text[from..].char_indices().take(MAX_SCAN) {
        end = from + i;
        if c.is_whitespace()
            || matches!(c, '"' | '\'' | '`' | '\\')
            || (matches!(c, ',' | ';' | '&' | '|') && starts_assignment(&text[end + 1..]))
        {
            break;
        }
        end += c.len_utf8();
    }
    let value = &text[from..end];
    from + value
        .trim_end_matches([',', ';', '.', ':', ')', '}', ']', '*', '>', '|'])
        .len()
}

/// `name=` or `name:`, after optional blanks: the next assignment of a list.
fn starts_assignment(rest: &str) -> bool {
    let rest = rest.trim_start_matches([' ', '\t']).as_bytes();
    rest.first()
        .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
        && rest
            .iter()
            .take(40)
            .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b' ')))
            .is_some_and(|c| matches!(c, b'=' | b':'))
}

// ── The judgement ────────────────────────────────────────────────────────────

/// Whether `v`, given to `name` in `form`, is a literal secret. In doubt it is not: a redacted
/// variable name or sentence loses a memory's meaning.
fn is_secret(v: &str, name: Name, form: Form) -> bool {
    let (env, quoted) = match form {
        Form::Env { quoted } => (true, quoted),
        Form::Quoted => (false, true),
        Form::Flag | Form::Bare => (false, false),
    };
    let password = match name {
        Name::Password | Name::Passphrase => true,
        Name::Pass => env,
        Name::Token => false,
    };
    let length = v.chars().take(MAX_VALUE + 1).count();
    if !(4..=MAX_VALUE).contains(&length) {
        return false;
    }
    let low = v.to_ascii_lowercase();
    let digit = v.bytes().any(|c| c.is_ascii_digit());
    let letter = v.chars().any(is_letter);
    let symbol = v.contains(|c| SYMBOLS.contains(c));
    if !(digit || letter) || is_mask(&low) || is_reference(v) || says_what_it_is(&low) {
        return false;
    }
    if KEYS_IN_VALUE.iter().any(|k| low.contains(k)) && !(digit && (quoted || symbol && password)) {
        return false;
    }
    if v.contains(char::is_whitespace)
        || (quoted && ["\\n", "\\r", "\\t"].iter().any(|e| v.contains(e)))
    {
        return quoted && password && (env || name == Name::Passphrase);
    }
    if v.bytes().all(|c| c.is_ascii_digit()) {
        return password && length >= 6;
    }
    if !quoted && v.contains(['(', '[', '<']) {
        return false; // code
    }
    if !quoted && !env && v.starts_with(|c| "&*!@~-=:|?>".contains(c)) {
        return false;
    }
    let compound = is_compound(v);
    let identifier = v.contains('_') && v.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_');
    if !password {
        return letter && digit && length >= 8 && !identifier && !compound;
    }
    match form {
        Form::Env { .. } => true,
        Form::Quoted => digit || symbol || v.chars().all(is_letter),
        Form::Flag | Form::Bare => {
            length >= 6
                && letter
                && (digit || symbol)
                && (form == Form::Flag
                    || !(identifier
                        || compound
                            && (v.contains('.') || v.starts_with(|c: char| c.is_ascii_digit()))))
        }
    }
}

/// An ASCII letter, or any other character that is no white space: no Unicode table to share.
const fn is_letter(c: char) -> bool {
    c.is_ascii_alphabetic() || !(c.is_ascii() || c.is_whitespace())
}

/// `****`, `xxxx`, `x-x-x`.
fn is_mask(low: &str) -> bool {
    let mut seen = low.chars();
    let first = seen.next();
    let second = low.chars().find(|&c| Some(c) != first);
    seen.all(|c| Some(c) == first || Some(c) == second)
}

/// A variable, a template, a path or a `scheme:` that says where the secret is.
fn is_reference(v: &str) -> bool {
    let scheme = v.bytes().take_while(u8::is_ascii_lowercase).count();
    v.starts_with(['$', '%', '<', '{', '[', '(', '/'])
        || ["./", "../", "~/"].iter().any(|p| v.starts_with(p))
        || (scheme >= 2
            && v[scheme..]
                .strip_prefix(':')
                .and_then(|rest| rest.chars().next())
                .is_some_and(|c| !c.is_whitespace()))
}

/// A placeholder, an ellipsis, a type, a state or an algorithm.
fn says_what_it_is(low: &str) -> bool {
    let b = low.as_bytes();
    let head: String = low
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
        .filter(|c| *c != '-')
        .collect();
    low.ends_with("...")
        || low.ends_with('…')
        || NOT_A_VALUE.contains(&head.as_str())
        || PLACEHOLDERS.iter().any(|p| {
            low.match_indices(p)
                .any(|(i, _)| i == 0 || !b[i - 1].is_ascii_alphabetic())
        })
}

/// Lower-case words with at most three digits at their ends, joined by `-`, `.` or `_`:
/// `auth-token-2`, `color.accent.500`, `12-character`.
fn is_compound(v: &str) -> bool {
    v.contains(['-', '.', '_'])
        && v.split(['-', '.', '_']).all(|part| {
            let digits = part.trim_start_matches(|c: char| c.is_ascii_lowercase());
            digits.len() <= 3 && digits.bytes().all(|c| c.is_ascii_digit())
        })
}
