# Redact password assignments (#1186)

## Outcome

A value given to a password or token name by assignment (`password: v`, `PASSWORD="v"`, `--password v`, `{"password": "v"}`) is
stored as `[REDACTED:password-assignment]` on every write path that takes the shared rules, live capture and backfill included (the
exceptions `docs/reference/redaction.md` lists stay as they are). Variable names, types,
references, placeholders and prose stay as written, and links keep their query credentials. The damage rate and the catch rate are
published for a committed synthetic corpus, and a test fails when either gets worse.

## Constraints

From the issue and the owner:

- "a value that is a reference rather than a secret: `${VAR}`, `$VAR`, `%VAR%`, `<placeholder>`, `***`, an empty value" is not redacted.
- "prose ("the password is stored in…"): this needs the assignment syntax, not just the word."
- "A link stays exempt (owner ruling: stored URLs keep their query credentials)."
- "Applied by both live capture and the backfill route." "The redaction stats and placeholders follow the existing rules' format."
- False positives are the risk: a redacted variable name or sentence loses a memory's meaning. When the two pull apart, a miss is preferred.
- Synthetic test data only; no real event is copied. Rewriting stored memories is the owner's decision.
- A rule change is a pair of PRs, memory-engine first, both quoting one `sha256sum` of `tests/fixtures/redaction-cases.jsonl`.
- Detectors stay linear, on the standard library; no regex engine in the module.

## What was measured

A prototype of the rule below, on invented texts in English and French (code, configuration, shell, prose, placeholders):

| Set | Clean texts damaged | Secrets caught | Standing |
|---|---|---|---|
| A, 261 texts, written with the rule | 0 of 222 | 37 of 39 | studied, not committed: the shared cases pin its forms |
| B, 400 texts, by an author who never saw the rule | 0 of 267 (first look, first version: 2) | 108 of 136 (first look: 94) | studied since |
| C, 300 texts, by a third author | 0 of 197 (first look, fifth version: 1) | 80 of 111 (first look: 78) | studied since |

The honest estimate is C's first look: **0.5 % of clean texts damaged (95 % interval 0.01 to 2.8 %), 70 % of secrets caught.**
On public source code (crates.io and PyPI packages, 1.4 GB, 117,653 distinct lines holding a key word) 189 lines match: 7 are wrong
(`Token: PULONG64`, `"output_token": "Jobs[-1].JobId"`), about a dozen are opaque request or pagination tokens, the rest are literal
credentials in code, tests and documentation.

## The rule

**Definitions**, so that Rust and Python agree. Digit: ASCII. Letter: ASCII, or any non-ASCII character that is not white space.
Lower-casing: ASCII only. White space: `White_Space`, as today. Lengths: characters. *Symbol*: one of `!@#$%^&*+?~`.

**Words.** A name is split, left to right, into runs of upper-case letters that no lower-case letter follows (`API` in `APIToken`), runs of lower-case
letters with at most one upper-case letter before them, and runs of digits; `_` and `-` only separate.

**Name.** A run of `[A-Za-z0-9_-]`, not one right after `[REDACTED:`; digits at its end are dropped. Where two or three words are named below, the ones before the
run may be joined to it by one space (`API key`, `mot de passe`). By its last word, any case:

- password names: `password`, `passwd`, `pwd`, `mdp`, `passphrase`, a word ending in `password` or `passwd` (`PGPASSWORD`), or `passe`
  after the words `mot de` (joined by a space, `_`, `-` or case);
- token names: `token`, `secret`, `apikey`, `pass`, `sshpass`, or `key` after `api`, `secret` or `access` (joined the same ways).
  `pass` and `sshpass` count as password names in the env form.

**Separator**, on the same line, after closing quotes, backslashes, `*` or `]`: `:`, `=`, `:=`, `=>` (a name followed by `==` or `::` has none), or the
space after a `--flag`. White space here is a space, a tab, U+00A0 or U+202F (French typography); `**` before a
space is skipped (Markdown).

**Value.** After a quote, which may follow backslashes (`\"password\": \"…\"`): up to the same quote after as many backslashes, on the same line, quotes and
backslashes left out of the span. Else up to white space, a quote or a backslash, stopping before `,;&|` plus a
new `name=` or `name:`, without trailing `,;.:)}]*>|`. Forms: *env* (upper-case name, `=` glued on both sides), *flag*, *quoted*, *bare*
(a value in backticks included, but not after an env name, where it is a command). A name closed by a quote takes a quoted value only, so `"password": 864000` is kept, as it is in a JSON tree.

**Refused in every form**

- under 4 or over 512 characters; at most two distinct characters; no letter or digit; a trailing ellipsis;
- a reference: starts with one of `$ % < { [ ( /`, with `./`, `../` or `~/`, or with two or more lower-case letters, `:` and no space (`arn:…`);
- a placeholder: one of `your votre change example exemple placeholder replace todo redacted`, any case, that no ASCII letter precedes
  (`changeme123`); so also a value that holds another rule's placeholder;
- a value whose head, all its leading `[A-Za-z0-9-]` with hyphens dropped, equals a word that says what it is: `true false null none undefined required optional string text
  boolean number integer unknown hidden disabled enabled empty prompt sha256 sha512 bcrypt scrypt argon2id pbkdf2`;
- `passw`, `secret`, `token` or `de passe` inside the value, unless it has a digit and is quoted, or has a digit and a symbol under a password name.

**Then accepted**

- with white space inside (or `\n`, `\r`, `\t` written as escapes, so that JSON text and its tree agree): only quoted, for a password name in env form or a `passphrase`;
- digits only: password names, 6 or more;
- unquoted: never with `(`, `[` or `<` inside; flag and bare: never with a leading `&*!@~-=:|?>`;
- token names: 8 or more, a letter and a digit, not an identifier with `_`, not a *compound*;
- password names: anything in env form; quoted with a digit or a symbol, or letters only; flag or bare with 6 or more, a letter, and a digit
  or a symbol; when bare, also no identifier with `_`, and no compound that holds a `.` or starts with a digit.

*Compound*, over the whole value: `[a-z]*[0-9]{0,3}([-._][a-z]*[0-9]{0,3})+` (`color.accent.500`, `12-character`).

## Decisions

1. **Position: last, after `high-entropy`, not before `hex-secret` as the issue proposed.** An earlier rule wins an overlap. In the issue's
   place, 13 shared cases change their placeholder, and a text already stored with `[REDACTED:hex-secret]` no longer equals its own re-import or its tombstone.
   Last, two cases change: `hex-run-31` and `json-short-hex-keeps-hex` give 31 hex digits to `api_key`, which the new rule rightly takes. They test
   the hex rule's length bound, so their key becomes `auth`, which only the hex rule knows. Price: a value that an earlier rule took in part keeps its rest, as today.
2. **A JSON key names its value.** A tool input is walked leaf by leaf, so `{"password": "hunter2"}` never shows the text rule its key; only the
   hex rule reads it today. After the hex check, `scrub_member` scrubs the leaf, then tests what is left as a *quoted* value under the key; a hit replaces the
   whole string. The key is read by the text rule's own name reader, from its end, so `X-Api-Key` and `mot de passe` count (`key_has_context` splits on `_` alone and stays the hex rule's).
   Scrubbing first needs no special case: a value that holds a placeholder is refused.
3. **The rate.** `tests/fixtures/password-assignments.jsonl` holds sets B and C and a third, D: 300 texts by an author who sees neither the rule
   nor these results. All three are committed before the detector exists, and D is scored for the first time when the code is final, so the history shows the order. D's first result is the published rate, with its counts and interval, whatever it is; if it changes
   the rule, the page says so. The test asserts, per set, the IDs of the clean texts the new
   rule damages and a floor of the secrets it catches, by the new rule alone, as in the table above.
4. **What escapes by choice**, listed on the page: an unquoted plain word or phrase (`password: otterpop`); a quoted phrase under a plain
   `password` name, which reads like an interface message; typed declarations (`TOKEN: &str = "…"`), `["--password", "x"]`, arrays, `name:`/`value:` pairs on two lines;
   a password that starts with a placeholder word (`changeit77`); words joined by `-`, `_` or `.` with neither digit nor symbol (`"correct-horse"`); a bare value with `_` or a leading symbol; digits under 6 or under `pass`; a token under 8 characters or
   without a digit; a value under 4 or over 512 characters; `-p hunter2`, `-u user:pw` and `Bearer x`, which are no assignment.
   Damaged by choice: an interface message under `passphrase` (`"Tap to unlock"`), the price of quoted passphrases (5 of the 247 secrets of B and C); a bare name with a digit at its end (`password=value2`, nothing separates it from `hunter2`); a long measure after a token name (`first token: 1234.56ms`); one plain word in a locale file
   (`"password": "Kennwort"`), the price of `"password": "azerty"`.
5. **What is already stored: a recommendation, the owner decides.** Do not rewrite: a rewrite would detach vectors and tombstone hashes and edit the
   append-only log. Instead, run the new rule over a *copy* of the store with a throwaway script that prints row IDs and rule names, never a value. The owner
   changes each password that is real, which also covers backups and exports, and uses `memory-engine-cli erase` where the text must go. The same reading
   shows the damage on real text, so it is best done before the release is deployed.

## Implementation sequence

`CONF` is `cargo test -p memory-engine --all-features --test redaction_conformance`; `UNIT` is `cargo test -p memory-engine --all-features --lib redact::`.

- [ ] **1. Free the two hex bound cases** (`tests/fixtures/redaction-cases.jsonl`, `FIXTURE_SHA256` in `tests/redaction_conformance.rs`). `api_key` becomes `auth` in
  the cases of decision 1. Red: `CONF` fails on the pin. Green: `CONF` passes on today's engine with the new digest, so the cases still test the
  hex rule alone. Commit: `test(redact): pin the hex length bound with a key only the hex rule knows`
- [ ] **2. Commit sets B, C and D** (`tests/fixtures/password-assignments.jsonl`; `tests/redaction_conformance.rs`, no new test target). Lines
  `{"set","id","text","secrets"}`, `text` and `secrets` through the existing `encode_string(…, true)`, as the shared fixture, so no scanner reads a token. Red: `password_corpus_is_sound`
  (canonical encoding, unique IDs, each secret found in its text) fails, file missing. Green: `CONF`; `gitleaks dir tests/fixtures` reports nothing. Commit: `test(redact): add a synthetic corpus of password assignments`
- [ ] **3. The text detector** (new `crates/memory-engine/src/redact/assignment.rs`; `redact/mod.rs`; the shared fixture; `tests/redaction_conformance.rs`).
  - Red, written first: about 40 shared cases `assign-…`; `password_assignment_rate` over B and C (decision 3). Guards that already pass and must stay green: `redaction_stays_bounded_on_hostile_input` with `password=`,
    `password="`, `--password ` and a 1 MiB `a-` run ending in `password`; `FRAGMENTS` with `password=`, `--password `, `mot de passe : `, `api key: `, `hunter2`, `\\`,
    `&user=` and `[REDACTED:password-assignment]`, for the property that every mix settles.
  - The shared cases hold every form the issue names (YAML, `.env`, `export`, flag, JSON text, escaped JSON), one case per refusal and per acceptance of the
    rule, both sides of each length bound, a link with `?password=`, `[REDACTED:github-token]: xylophone9` (kept: the name is a placeholder's), and what the two languages read differently: `é` and a superscript
    digit in a value, U+00A0 before the colon, U+001C inside a value, a multibyte character just before `passe`.
  - The fixture's encoding hides the first character of each alphanumeric run, so a camel-case name stays readable: a name whose last word survives that (`dbPassword`,
    `PGPASSWORD`) with a quoted value would make `fixture_is_canonical_and_holds_no_secret` fail, so those cases take unquoted values there; `redact/tests.rs` covers the quoted form.
  - Change: `pub(super) fn detect(text: &str) -> Vec<(usize, usize)>`, the value spans in order; `collect` calls it last and adds each span that overlaps none and does not start
    in a link's body. `password-assignment` joins `FIXED_RULES`. The value scan stops at the length cap, which keeps `password=password=…` linear.
  - Green: `CONF`, `UNIT`, new digest pinned. Commit: `feat(redact): redact password assignments in text`
- [ ] **4. The JSON member** (`redact/assignment.rs`, `redact/mod.rs`, `redact/tests.rs`, the shared fixture and its pin in `tests/redaction_conformance.rs`). Red: `json-password-member`,
  `json-x-api-key-member` and `json-mot-de-passe-member` fail `fixture_json_cases_pass_the_json_walk` under `UNIT`, beside `json-password-kept` (one document: a number, an array, a reference, a value with an
  escaped line end); unit tests for a camel-case key and a denylist literal inside the value. Change: `pub(super) fn is_secret_member(key: &str, value: &str) -> bool`, called by `scrub_member` as in decision 2; it adds 1
  to the count. Green: `UNIT`, `CONF`. Commit: `feat(redact): read a JSON key as the name of its password`
- [ ] **5. Both capture routes** (`tests/redaction_write_paths.rs`). `a_captured_event_redacts_its_texts` and `an_import_redacts_with_the_denylist` gain a prompt, a `--password` command and a `{"password": …}` input: the
  value is absent from the stored payloads and the counts rise by one each. The code is in place by then, so each is shown red by removing the call in `collect`, and the JSON input by removing the one in `scrub_member`.
  Green: `cargo test -p memory-engine --all-features --test redaction_write_paths`. Commit: `test(redact): cover password assignments on capture and backfill`
- [ ] **6. Score set D once, then document** (both fixtures' tests, `docs/reference/redaction.md`, `docs/reference/crate-layout.md`, the module doc in `redact/mod.rs`). Red: `password_assignment_rate` has no entry for D.
  Its first result goes into the test and the page as it is. Green: `CONF`, Sphinx without a warning. Commit: `docs(redact): state the password rule, its rate and its gaps`

**The knowledge-base port** is a separate PR after this one merges, quoting the same digest: the shared fixture and its pin; the detector called last in `_collect` and in `_PLACEHOLDERS`; the definitions above
rather than `\w`, `\s`, `str.isdigit`, `str.isspace` or `str.lower`; `_redact_member` as in decision 2; its own 31-digit `api_key` test moved to `auth`; a `password=` shape in its hostile inputs. One recorded run of both engines on the
corpus must agree text for text. Running its `redact --rewrite` over stored text is the owner's call.

## Documentation

`docs/reference/redaction.md`: rule 6 in the table and the rule in words; the JSON paragraph (a key now names a password as well as a hex value); the rate table; decision 4's lists; and that rows stored earlier keep their values,
and that a memory forgotten before the upgrade no longer matches its tombstone if it held an assignment. `crate-layout.md`: `assignment`. The PR body says that a backfill dry run reviewed before the upgrade must be
repeated, because its digest covers the redacted effects. No public API changes, so no new sample.

## Testing

| Acceptance criterion | Item |
|---|---|
| Corpus of the forms, positive and negative: JSON, YAML, `.env`, `export`, flag | 2, 3, 4 |
| `?password=` inside a link is a negative test | 3 |
| Applied by live capture and backfill | 5 |
| Stats and placeholders in the existing format | 3 (placeholder), 5 (counts) |

Unit and integration levels, with the existing property and hostile-input tests; no end-to-end run, because the routes are exercised in process by item 5.

## Verification

Every write path passes through this code, so every command of the "Verify" block of `AGENTS.md`, unpiped, on the final commit, and `cargo +1.89 check -p memory-engine` for the new module. `git diff` on the shared fixture shows the header, the two cases of item 1 and added lines only. Skipped: the image build and
the full MSRV job (no dependency, `Containerfile` or lock change). The PR says `Fixes #1186` and quotes `sha256sum tests/fixtures/redaction-cases.jsonl`.
