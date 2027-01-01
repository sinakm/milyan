//! The redactor: removes credentials from text before the model sees it.
//!
//! It knows credentials in two ways. The secret broker tells it the value of
//! every secret it holds, and those are found exactly, also when they are
//! base64, URL or JSON encoded. And it has rules for the shapes credentials
//! have: a private key block, an `AKIA…` access key, a `token = …` line.
//!
//! What it cannot do: find a secret the text holds in a form it does not
//! know, such as reversed, split over two lines, or inside a larger base64
//! string. A model that can run commands can produce such forms. The real
//! protection is that secrets do not enter the sandbox at all; the redactor
//! is for the ones that are there anyway, in a file or in a tool's output.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Mutex, PoisonError, RwLock};

use aho_corasick::{AhoCorasick, MatchKind};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use regex::Regex;

use crate::{Error, Result};

/// A known secret shorter than this is not searched for: a short value is
/// found inside ordinary words, and every hit would damage the text.
pub const MIN_KNOWN_LEN: usize = 8;

/// The capture group of a rule that marks the secret inside the match. A
/// rule without it has the whole match replaced.
const SECRET_GROUP: &str = "secret";

/// The shortest value the `assignment` rule takes for a secret.
const MIN_ASSIGNED_LEN: usize = 20;

/// The least bits per character the `assignment` rule asks of a value. An
/// English word or an identifier stays under it; a random key is above.
const MIN_ASSIGNED_ENTROPY: f64 = 3.5;

/// Text after redaction, with the number of replacements made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redacted {
    pub text: String,
    pub hits: usize,
}

/// A rule the config adds: a name and a regular expression. A capture group
/// named `secret` marks the part to replace; without one, the whole match
/// is replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomRule {
    pub name: String,
    pub regex: String,
}

/// Which rules a redactor has. The secrets the broker holds are always
/// searched for; this is about the shapes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rules {
    /// Use the built-in rules.
    pub builtin: bool,
    /// Names of built-in rules to leave out.
    pub disabled: Vec<String>,
    pub custom: Vec<CustomRule>,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            builtin: true,
            disabled: Vec::new(),
            custom: Vec::new(),
        }
    }
}

/// The built-in rules: name and expression. Order matters where two rules
/// can match one text: the first one names it.
const BUILTIN: &[(&str, &str)] = &[
    (
        "private-key",
        r"-----BEGIN [A-Z ]*PRIVATE KEY-----(?s:.*?)(?:-----END [A-Z ]*PRIVATE KEY-----|\z)",
    ),
    ("aws-access-key", r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b"),
    (
        "github-token",
        r"\b(?:gh[pousr]_[A-Za-z0-9]{36,}|github_pat_[A-Za-z0-9_]{22,})\b",
    ),
    ("slack-token", r"\bxox[abposr]-[A-Za-z0-9-]{10,}"),
    ("anthropic-key", r"\bsk-ant-[A-Za-z0-9_-]{20,}"),
    ("openai-key", r"\bsk-(?:proj-)?[A-Za-z0-9_-]{32,}"),
    ("google-api-key", r"\bAIza[0-9A-Za-z_-]{35}\b"),
    ("stripe-key", r"\b[sr]k_live_[0-9A-Za-z]{16,}\b"),
    (
        "jwt",
        r"\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}",
    ),
    (
        "authorization-header",
        r#"(?i)\b(?:proxy-)?authorization["']?\s*[:=]\s*["']?(?:bearer|basic|token)\s+(?P<secret>[A-Za-z0-9._~+/=-]{16,})"#,
    ),
    (
        "url-password",
        r"[A-Za-z][A-Za-z0-9+.-]*://[^/\s:@]+:(?P<secret>[^@\s/]{6,})@",
    ),
    (
        ASSIGNMENT,
        r#"(?i)\b[A-Za-z0-9_.-]*(?:api[_-]?key|secret|token|passwd|password|private[_-]?key|access[_-]?key)[A-Za-z0-9_-]*["']?\s*[:=]\s*["']?(?P<secret>[A-Za-z0-9+/_.=-]{20,})"#,
    ),
];

/// The rule for `name = value` lines. Its value must also look random.
const ASSIGNMENT: &str = "assignment";

/// Names of the built-in rules, in the order they run.
pub fn builtin_rule_names() -> Vec<&'static str> {
    BUILTIN.iter().map(|(name, _)| *name).collect()
}

/// The rule for a password inside a URL.
const URL_PASSWORD: &str = "url-password";

struct Rule {
    name: String,
    regex: Regex,
    /// A second test the matched value must pass.
    also: Option<fn(&str) -> bool>,
}

/// The secrets the broker told the redactor about, in every form searched
/// for, and the automaton that finds them.
#[derive(Default)]
struct Known {
    /// Form of a secret, and the secret's name.
    forms: Vec<(String, String)>,
    matcher: Option<AhoCorasick>,
}

/// Finds credentials in text and replaces each with `[REDACTED:<name>]`.
///
/// It can be told a secret's value and never gives one back: there is no
/// method that returns what it holds.
pub struct Redactor {
    rules: Vec<Rule>,
    known: RwLock<Known>,
    /// Replacements made so far, by name.
    hits: Mutex<BTreeMap<String, u64>>,
}

impl fmt::Debug for Redactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.rules.iter().map(|rule| rule.name.as_str()).collect();
        f.debug_struct("Redactor").field("rules", &names).finish()
    }
}

impl Default for Redactor {
    fn default() -> Self {
        Self::builtin()
    }
}

impl Redactor {
    /// A redactor with the built-in rules.
    pub fn builtin() -> Self {
        Self::new(&Rules::default()).expect("the built-in rules are valid")
    }

    /// A redactor with the rules the config asks for. Fails on a custom
    /// rule that is not a valid expression or that can match nothing at
    /// all, and on a disabled name that no built-in rule has.
    pub fn new(rules: &Rules) -> Result<Self> {
        let names = builtin_rule_names();
        if let Some(unknown) = rules
            .disabled
            .iter()
            .find(|name| !names.contains(&name.as_str()))
        {
            return Err(Error::Config(format!(
                "redaction.disable names {unknown}, which is not a built-in rule. \
                 The rules are: {}",
                names.join(", ")
            )));
        }
        let mut built = Vec::new();
        if rules.builtin {
            for (name, expression) in BUILTIN {
                if rules.disabled.iter().any(|disabled| disabled == name) {
                    continue;
                }
                built.push(Rule {
                    name: (*name).to_string(),
                    regex: Regex::new(expression).expect("a built-in rule is a valid expression"),
                    also: match *name {
                        ASSIGNMENT => Some(looks_random),
                        URL_PASSWORD => Some(not_a_word),
                        _ => None,
                    },
                });
            }
        }
        for custom in &rules.custom {
            let name = &custom.name;
            if name.is_empty()
                || !name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return Err(Error::Config(format!(
                    "redaction rule name {name:?} must be letters, digits, - and _"
                )));
            }
            let regex = Regex::new(&custom.regex).map_err(|error| {
                Error::Config(format!("redaction rule {name} is not valid: {error}"))
            })?;
            if regex.is_match("") {
                return Err(Error::Config(format!(
                    "redaction rule {name} matches empty text, so it would match everywhere"
                )));
            }
            built.push(Rule {
                name: name.clone(),
                regex,
                also: None,
            });
        }
        Ok(Self {
            rules: built,
            known: RwLock::default(),
            hits: Mutex::default(),
        })
    }

    /// Tells the redactor the value of the secret named `name`, so that it
    /// is found wherever it appears. A value shorter than
    /// [`MIN_KNOWN_LEN`] is not kept.
    pub fn learn(&self, name: &str, value: &str) {
        if value.len() < MIN_KNOWN_LEN {
            return;
        }
        let mut known = self.known.write().unwrap_or_else(PoisonError::into_inner);
        if known.forms.iter().any(|(form, _)| form == value) {
            return;
        }
        for form in forms(value) {
            if !known.forms.iter().any(|(have, _)| *have == form) {
                known.forms.push((form, name.to_string()));
            }
        }
        // The longest form wins: a padded base64 form holds the unpadded one.
        known.matcher = AhoCorasick::builder()
            .match_kind(MatchKind::LeftmostLongest)
            .build(known.forms.iter().map(|(form, _)| form.as_str()))
            .ok();
    }

    /// Replaces each credential found with `[REDACTED:<name>]`.
    pub fn redact(&self, text: &str) -> Redacted {
        let mut text = text.to_string();
        let hits = self.redact_in_place(&mut text);
        Redacted { text, hits }
    }

    /// [`Redactor::redact`] on a string the caller owns. Text without a
    /// credential is not copied. Returns the number of replacements.
    pub fn redact_in_place(&self, text: &mut String) -> usize {
        let found = self.replace_all(text);
        if !found.is_empty() {
            let mut hits = self.hits.lock().unwrap_or_else(PoisonError::into_inner);
            for name in &found {
                *hits.entry(name.clone()).or_default() += 1;
            }
        }
        found.len()
    }

    /// [`Redactor::redact_in_place`] without adding to [`Redactor::hits`].
    /// For a second pass over text that was counted on its first.
    pub fn redact_uncounted(&self, text: &mut String) -> usize {
        self.replace_all(text).len()
    }

    /// Replaces every credential in `text` and returns the name of each.
    fn replace_all(&self, text: &mut String) -> Vec<String> {
        let mut found: Vec<String> = Vec::new();
        if let Some(clean) = self.replace_known(text, &mut found) {
            *text = clean;
        }
        for rule in &self.rules {
            if let Some(clean) = replace_rule(rule, text, &mut found) {
                *text = clean;
            }
        }
        found
    }

    /// Replacements made since the redactor was built, by the name of the
    /// secret or rule, in name order.
    pub fn hits(&self) -> Vec<(String, u64)> {
        self.hits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(name, count)| (name.clone(), *count))
            .collect()
    }

    fn replace_known(&self, text: &str, found: &mut Vec<String>) -> Option<String> {
        let known = self.known.read().unwrap_or_else(PoisonError::into_inner);
        let matcher = known.matcher.as_ref()?;
        let mut clean = String::new();
        let mut copied = 0;
        for hit in matcher.find_iter(text) {
            let name = &known.forms[hit.pattern().as_usize()].1;
            clean.push_str(&text[copied..hit.start()]);
            clean.push_str(&placeholder(name));
            copied = hit.end();
            found.push(name.clone());
        }
        if copied == 0 {
            return None;
        }
        clean.push_str(&text[copied..]);
        Some(clean)
    }
}

/// How every placeholder starts. Text that already holds one is not
/// redacted a second time.
const PLACEHOLDER_START: &str = "[REDACTED:";

/// What stands where a credential was.
fn placeholder(name: &str) -> String {
    format!("{PLACEHOLDER_START}{name}]")
}

/// Whether the password of a URL is more than letters: `user:password@host`
/// in a manual is not a credential.
fn not_a_word(value: &str) -> bool {
    !value.chars().all(|c| c.is_ascii_alphabetic())
}

fn replace_rule(rule: &Rule, text: &str, found: &mut Vec<String>) -> Option<String> {
    let mut clean = String::new();
    let mut copied = 0;
    for captures in rule.regex.captures_iter(text) {
        let Some(secret) = captures.name(SECRET_GROUP).or_else(|| captures.get(0)) else {
            continue;
        };
        let value = secret.as_str();
        // A value that is followed by `(` is a function being called.
        let called = text[secret.end()..].starts_with('(');
        if value.is_empty()
            || value.starts_with(PLACEHOLDER_START)
            || rule.also.is_some_and(|passes| called || !passes(value))
        {
            continue;
        }
        clean.push_str(&text[copied..secret.start()]);
        clean.push_str(&placeholder(&rule.name));
        copied = secret.end();
        found.push(rule.name.clone());
    }
    if copied == 0 {
        return None;
    }
    clean.push_str(&text[copied..]);
    Some(clean)
}

/// Whether a value assigned to a name like `token` is a key and not a word,
/// a path or an identifier: long, with letters and digits, and with its
/// characters spread the way random ones are.
fn looks_random(value: &str) -> bool {
    if value.len() < MIN_ASSIGNED_LEN
        || !value.chars().any(|c| c.is_ascii_digit())
        || !value.chars().any(|c| c.is_ascii_alphabetic())
    {
        return false;
    }
    let mut counts: BTreeMap<char, usize> = BTreeMap::new();
    for c in value.chars() {
        *counts.entry(c).or_default() += 1;
    }
    let total = value.chars().count() as f64;
    let entropy: f64 = counts
        .values()
        .map(|&count| {
            let share = count as f64 / total;
            -share * share.log2()
        })
        .sum();
    entropy >= MIN_ASSIGNED_ENTROPY
}

/// The forms a secret is searched for in: as it is, base64 in four
/// variants, and URL and JSON encoded where that changes it.
fn forms(value: &str) -> Vec<String> {
    let mut forms = vec![value.to_string()];
    for engine in [&STANDARD, &URL_SAFE] {
        forms.push(engine.encode(value));
    }
    for engine in [&STANDARD_NO_PAD, &URL_SAFE_NO_PAD] {
        forms.push(engine.encode(value));
    }
    forms.push(percent_encoded(value));
    if let Ok(json) = serde_json::to_string(value) {
        forms.push(json[1..json.len() - 1].to_string());
    }
    let mut unique: Vec<String> = Vec::new();
    for form in forms {
        if !unique.contains(&form) {
            unique.push(form);
        }
    }
    unique
}

fn percent_encoded(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}
