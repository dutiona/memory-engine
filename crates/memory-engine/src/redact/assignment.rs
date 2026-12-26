//! The `password-assignment` detector (#1186): the value given to a password or token name by
//! `:`, `=`, `:=`, `=>` or a command-line flag. The rule in words, its measured rate and what it
//! leaves out by choice are in `docs/reference/redaction.md`.
//!
//! Digits, letter case and the characters of a name are ASCII, and lengths count characters, so
//! the two engines need no Unicode table but `White_Space`.

use std::collections::HashSet;

use super::Runs;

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

/// How a value is written after its name; none of these is a bare value.
#[derive(Clone, Copy, Default)]
struct Form {
    /// `NAME=value`: an upper-case name and nothing around the `=`.
    env: bool,
    quoted: bool,
    /// `--name value` or `--name=value`.
    flag: bool,
}

/// The value spans of the text's password and token assignments, in order.
pub(super) fn detect(text: &str) -> Vec<(usize, usize)> {
    let names = Runs::new(text, is_name_char);
    let mut found: Vec<(usize, usize)> = Vec::new();
    for (&start, &end) in names.starts.iter().zip(&names.ends) {
        if found
            .last()
            .is_some_and(|&(_, value_end)| start < value_end)
        {
            continue;
        }
        if let Some(name) = classify(text, start, end)
            && let Some((from, to, form)) = value(text, start, end)
            && is_secret(&text[from..to], name, form)
        {
            found.push((from, to));
        }
    }
    found
}

/// Whether a JSON string under `key` is a password or a token: `value` read as a quoted value.
pub(super) fn is_secret_member(key: &str, value: &str) -> bool {
    let quoted = Form {
        quoted: true,
        ..Form::default()
    };
    let start = key.trim_end_matches(is_name_char).len();
    classify(key, start, key.len()).is_some_and(|name| is_secret(value, name, quoted))
}

const fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-')
}

// ── Names ────────────────────────────────────────────────────────────────────

/// The name `text[start..end]`, read by its last word; a placeholder's rule is no name.
fn classify(text: &str, start: usize, end: usize) -> Option<Name> {
    if text[..start].ends_with("[REDACTED:") {
        return None;
    }
    let run = text[start..end].trim_end_matches(|c: char| !c.is_ascii_alphabetic());
    let (rest, last) = split_last_word(run)?;
    // `API key`, `mot de passe`: the words before the last one may stand before the run.
    let before = |n| word_before(text, start, rest, n).map(str::to_ascii_lowercase);
    match last.to_ascii_lowercase().as_str() {
        "passphrase" => Some(Name::Passphrase),
        "pwd" | "mdp" => Some(Name::Password),
        word if word.ends_with("password") || word.ends_with("passwd") => Some(Name::Password),
        "pass" | "sshpass" => Some(Name::Pass),
        "token" | "secret" | "apikey" => Some(Name::Token),
        "key" => matches!(before(1)?.as_str(), "api" | "secret" | "access").then_some(Name::Token),
        "passe" => (before(1)? == "de" && before(2)? == "mot").then_some(Name::Password),
        _ => None,
    }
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
                .trim_end_matches(|c: char| c.is_ascii_alphabetic())
                .len();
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
    let last = run.chars().next_back()?;
    let from = if last.is_ascii_lowercase() {
        let rest = run.trim_end_matches(|c: char| c.is_ascii_lowercase());
        rest.len() - usize::from(rest.ends_with(|c: char| c.is_ascii_uppercase()))
    } else if last.is_ascii_uppercase() {
        run.trim_end_matches(|c: char| c.is_ascii_uppercase()).len()
    } else {
        run.trim_end_matches(|c: char| c.is_ascii_digit()).len()
    };
    Some(run.split_at(from))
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
    let name = &text[start..end];
    let tail = text[end..].trim_start_matches(['\\', '"', '\'', '`', '*', ']']);
    let closers = &text[end..text.len() - tail.len()];
    let after = skip_blanks(text, end + closers.len());
    let rest = &text[after..];
    let flag = name.starts_with("--");
    let mut from = if rest.starts_with(":=") || rest.starts_with("=>") {
        after + 2
    } else if rest.starts_with("==") || rest.starts_with("::") {
        return None;
    } else if rest.starts_with(['=', ':']) {
        after + 1
    } else if flag && closers.is_empty() && after > end {
        after
    } else {
        return None;
    };
    // Markdown: `**Password:** value`.
    if text[from..].starts_with("** ") || text[from..].starts_with("**\t") {
        from += 2;
    }
    from = skip_blanks(text, from);
    let env = after == end
        && rest.starts_with('=')
        && from == after + 1
        && !name.contains(|c: char| c.is_ascii_lowercase());
    let opening = text[from..].trim_start_matches('\\');
    let open = text.len() - opening.len();
    let mark = opening.chars().next();
    if closers.contains(['"', '\'']) && !matches!(mark, Some('"' | '\'')) {
        return None; // `"password": 864000`: JSON, where only a string is text
    }
    if let Some(quote @ ('"' | '\'' | '`')) = mark {
        let to = closing_quote(text, open + 1, quote, open - from)?;
        let quoted = quote != '`';
        if env && !quoted {
            return None; // a command's output
        }
        let form = Form {
            env,
            quoted,
            flag: false,
        };
        return Some((open + 1, to, form));
    }
    let form = Form {
        env,
        quoted: false,
        flag,
    };
    Some((from, unquoted_end(text, from)?, form))
}

/// The start of the closing quote's escape: the same quote after as many backslashes. The value may
/// end in backslashes of its own, which that level of quoting doubles.
fn closing_quote(text: &str, from: usize, quote: char, escapes: usize) -> Option<usize> {
    let mut run = 0;
    for (i, c) in text[from..].char_indices().take(MAX_SCAN + escapes) {
        if c == '\n' {
            return None;
        }
        if c == quote && run % (2 * (escapes + 1)) == escapes {
            return Some(from + i - escapes);
        }
        run = if c == '\\' { run + 1 } else { 0 };
    }
    None
}

/// Where an unquoted value ends: at white space, a quote or a backslash, or before a delimiter
/// and a new assignment, without trailing punctuation. A run longer than the scan is no value.
fn unquoted_end(text: &str, from: usize) -> Option<usize> {
    let run: String = text[from..]
        .char_indices()
        .take(MAX_SCAN + 1)
        .take_while(|&(i, c)| {
            !(c.is_whitespace()
                || matches!(c, '"' | '\'' | '`' | '\\')
                || (matches!(c, ',' | ';' | '&' | '|') && starts_assignment(&text[from + i + 1..])))
        })
        .map(|(_, c)| c)
        .collect();
    let value = run.trim_end_matches([',', ';', '.', ':', ')', '}', ']', '*', '>', '|']);
    (run.chars().count() <= MAX_SCAN).then_some(from + value.len())
}

/// `name=` or `name:`, the next assignment of a list: a letter or `_`, then name characters, dots
/// and spaces (`User Id=`), 40 characters at most, blanks before it included.
fn starts_assignment(rest: &str) -> bool {
    let mut rest = rest
        .chars()
        .take(40)
        .skip_while(|c| matches!(c, ' ' | '\t'));
    rest.next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && rest
            .find(|&c| !(is_name_char(c) || matches!(c, '.' | ' ')))
            .is_some_and(|c| matches!(c, '=' | ':'))
}

// ── The judgement ────────────────────────────────────────────────────────────

/// Whether `v`, given to `name` in `form`, is a literal secret. In doubt it is not: a redacted
/// variable name or sentence loses a memory's meaning.
fn is_secret(v: &str, name: Name, form: Form) -> bool {
    let Form { env, quoted, flag } = form;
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
    if env {
        return true;
    }
    if quoted {
        return digit || symbol || v.chars().all(is_letter);
    }
    let doubtful =
        identifier || compound && (v.contains('.') || v.starts_with(|c: char| c.is_ascii_digit()));
    length >= 6 && letter && (digit || symbol) && (flag || !doubtful)
}

/// An ASCII letter, or any other character that is no white space: no Unicode table to share.
const fn is_letter(c: char) -> bool {
    c.is_ascii_alphabetic() || !(c.is_ascii() || c.is_whitespace())
}

/// `****`, `xxxx`, `x-x-x`.
fn is_mask(low: &str) -> bool {
    low.chars().collect::<HashSet<_>>().len() <= 2
}

/// A variable, a template, a path, or a link or `scheme:` that says where the secret is.
fn is_reference(v: &str) -> bool {
    let scheme = v.bytes().take_while(u8::is_ascii_lowercase).count();
    let link = v.split_once("://").is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'.' | b'-'))
    });
    v.starts_with(['$', '%', '<', '{', '[', '(', '/'])
        || ["./", "../", "~/"].iter().any(|p| v.starts_with(p))
        || link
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
